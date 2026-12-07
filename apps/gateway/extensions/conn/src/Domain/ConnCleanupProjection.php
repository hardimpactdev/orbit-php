<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationOutcome;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Completes the admitted revision from the signed executor's receipt. */
final readonly class ConnCleanupProjection implements DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct, private ConnOperationCompletion $completion) {}

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            DB::table('operations')->where('id', 0)->update(['id' => 0]);
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $plan = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::string($plan['status'] ?? null);
            if (! RustReceiptPlan::owns($operation) || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('conn.cleanup_receipt_invalid');
            }
            $outcome = match ($status) {
                'succeeded' => $this->success($operation),
                'failed' => self::failed(),
                'cancelled' => OperationOutcome::cancelled([]),
            };
            $data = [...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms'] ?? null),
                ValidatedData::integer($engine['finished_ms'] ?? null)))->times(),
                'status' => $outcome->status->value, 'error_code' => $outcome->errorCode];
            $operation = $this->direct->project($operation, $data, $outcome->result ?? []);
            $this->completion->complete($operation, $outcome);
        });
    }

    private function success(Operation $operation): OperationOutcome
    {
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'revoke-access')->first();
        if ($step === null || $step->status !== 'done' || $step->action !== 'conn.access.revoke'
            || $step->node_id !== $operation->node_id || $step->target !== (string) $operation->node_id
            || $step->first_order_expires_ms === null || ! is_string($step->output)) {
            return self::failed();
        }
        $receipt = json_decode($step->output, true);
        if (! is_array($receipt) || ($receipt['mode'] ?? null) !== 'gateway_cleanup'
            || ($receipt['environment_id'] ?? null) !== $operation->target_id
            || ($receipt['revision'] ?? null) !== $operation->input['cleanup_version']
            || ! is_int($count = $receipt['revoked_sessions'] ?? null) || $count < 0 || $count > 4096) {
            return self::failed();
        }

        return OperationOutcome::succeeded(['backend' => 'revoked', 'revoked_sessions' => $count]);
    }

    private static function failed(): OperationOutcome
    {
        return OperationOutcome::failed('conn.revocation_failed', ['error_code' => 'conn.revocation_failed']);
    }
}
