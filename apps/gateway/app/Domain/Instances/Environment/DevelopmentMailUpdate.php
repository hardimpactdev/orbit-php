<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Terminal projection for the executor mail update. */
final readonly class DevelopmentMailUpdate implements DirectOperationReceiptProjection
{
    public const string Kind = 'instance.mail_update';

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || $current->kind !== self::Kind || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('engine.mail_update_outcome_invalid');
            }
            $code = null;
            $result = [];
            if ($status === 'succeeded') {
                $result = ValidatedData::object($engine['receipt_result'] ?? []);
                if (! is_array($result['mail'] ?? null) || ($result['mail']['ports'] ?? null) !== [1025, 2525]) {
                    throw new RuntimeException('engine.mail_update_outcome_invalid');
                }
            } elseif ($status === 'failed') {
                $code = match (true) {
                    ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                    in_array($outcome['failed_step'] ?? null, ['preview-mailer', 'edit-mailer'], true) => 'env.configuration_invalid',
                    ($outcome['failed_step'] ?? null) === 'check-proxy-binary' => 'instance.host_unavailable',
                    in_array($outcome['error_code'] ?? null, ['process.target_inactive', 'instance.host_unavailable', 'env.configuration_invalid'], true)
                        => $outcome['error_code'],
                    default => 'instance.mail_update_failed',
                };
                $result['error_code'] = $code;
            }
            app(DirectOperation::class)->project($current, [
                ...(new EngineRun($current->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $code,
            ], $result);
        });
    }
}
