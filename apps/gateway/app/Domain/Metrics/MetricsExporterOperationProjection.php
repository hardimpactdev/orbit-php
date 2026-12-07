<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class MetricsExporterOperationProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct, private ExporterPackageOwnership $ownership) {}

    public function input(Operation $operation): array
    {
        return ['intent' => $operation->input];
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
            if ($current->lock_key !== MetricsMutationFence::LockKey
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('metrics.receipt_outcome_invalid');
            }

            // Orbit owns the package only when its own install step ran: admission plans that step only for an absent package.
            $install = OperationEngineStep::query()->where('operation_id', $current->id)->where('name', 'install-exporter-package')->first();
            if ($install !== null && $install->status === 'done') {
                $this->ownership->record(ValidatedData::integer($current->input['exporter_node_id']));
            }
            $absent = OperationEngineStep::query()->where('operation_id', $current->id)
                ->whereIn('name', ['remove-exporter-package', 'verify-exporter-package-absent'])->where('status', 'done')->exists();
            if ($current->kind === 'metrics.exporter_disable' && $absent) {
                $this->ownership->forget(ValidatedData::integer($current->input['exporter_node_id']));
            }
            $this->apply($current, [
                ...(new EngineRun($current->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status,
                'error_code' => match (true) {
                    ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
                    $status === 'failed' => 'operation.native_failed',
                    default => null,
                },
            ]);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        if (! RustReceiptPlan::owns($operation) && $data['status'] === OperationStatus::Succeeded->value && $operation->input['enabled'] === false
            && ($operation->input['package_owned'] ?? false) === true) {
            $this->ownership->forget(ValidatedData::integer($operation->input['exporter_node_id']));
        }
        $result = $data['status'] === OperationStatus::Succeeded->value
            ? ['node_id' => $operation->input['exporter_node_id'], 'status' => $operation->input['enabled'] ? 'enabled' : 'disabled',
                'preference_only' => $operation->input['runtime'] === null]
            : ['error_code' => $data['error_code'] ?? null];

        if (($operation->state['exporter_residue'] ?? []) !== []) {
            $result['residue'] = $operation->state['exporter_residue'];
        }

        return $this->direct->project($operation, $data, $result);
    }
}
