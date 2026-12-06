<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentImportProjection;
use App\Domain\Instances\Power\ExecutorFence;
use App\Domain\Instances\Power\ExecutorWake;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Infrastructure\Executor\SignedExecutorJournal;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

/** Projects a committed Rust outcome before the durable subscriber acknowledges its delivery. */
final readonly class RustInstanceSettlement
{
    public function apply(int $id, string $kind): void
    {
        if ($kind === 'instance.env_import') {
            app(NativeInstanceEnvironmentImportProjection::class)->settleEngine($id);

            return;
        }
        if ($kind === 'instance.wake') {
            $this->handoffWake($id);

            return;
        }
        if (! in_array($kind, ['instance.complete', 'instance.unregister', 'instance.register', PhpSymbolIndexRefresh::Kind], true)) {
            return;
        }
        DB::transaction(static function () use ($id, $kind): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            if ($kind === 'instance.unregister' && isset($engine['receipt_plan'])) {
                return;
            }
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if ($finished === null) {
                return;
            }
            $outcome = ValidatedData::object($engine['instance_outcome'] ?? []);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            $result = ValidatedData::object($outcome['result'] ?? []);
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Cancelled->value], true)) {
                throw new RuntimeException('engine.instance_outcome_invalid');
            }
            if ($kind === 'instance.complete' && (! RustInstanceAdmission::ownsComplete($operation)
                || $operation->lock_key !== OperationStore::lockKey('instance', $operation->target_id)
                || ($result['instance_id'] ?? null) !== $operation->target_id
                || ! is_bool($result['ready'] ?? null)
                || ! in_array($status, ['succeeded', 'cancelled'], true)
                || $result['ready'] !== ($status === 'succeeded'))) {
                throw new RuntimeException('engine.instance_outcome_invalid');
            }
            if ($kind === PhpSymbolIndexRefresh::Kind && (! RustPhpIndex::owns($operation)
                || $operation->lock_key !== OperationStore::lockKey('instance', $operation->target_id)
                || ($status === 'succeeded' && ($result['commit'] ?? null) !== ($operation->input['seed_commit'] ?? null)))) {
                throw new RuntimeException('engine.instance_outcome_invalid');
            }
            if ($kind === 'instance.complete' && $operation->cancel_requested_at !== null) {
                $status = OperationStatus::Cancelled->value;
                $outcome['error_code'] = 'operation.cancelled';
                $result = ['instance_id' => $operation->target_id, 'ready' => false];
            }
            $precision = $kind === 'instance.complete' ? 'millisecond' : 'second';
            $data = ['run_id' => 'engine-'.$operation->id, 'status' => $status,
                'started_at' => Carbon::createFromTimestampMs($started)->toIso8601ZuluString($precision),
                'finished_at' => Carbon::createFromTimestampMs($finished)->toIso8601ZuluString($precision),
                'error_code' => ValidatedData::nullableString($outcome['error_code'] ?? null),
                'result' => $result];
            if ($kind === 'instance.complete') {
                app(InstanceCompleteProjection::class)->apply($operation, $data);
            } elseif ($kind === PhpSymbolIndexRefresh::Kind) {
                if ($status === 'failed' && is_string($result['failed_phase'] ?? null)) {
                    $data['failure'] = ['failed_step' => $result['failed_phase'], 'stderr_recorded' => false];
                }
                app(PhpSymbolIndexRefresh::class)->apply($operation, $data);
            } elseif ($kind === 'instance.register') {
                app(InstanceRegisterResult::class)->apply($operation, $data);
            } else {
                app(InstanceUnregisterProjection::class)->applyRust($operation, $data);
            }
        });
    }

    private function handoffWake(int $id): void
    {
        DB::transaction(static function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            $state = $operation->state ?? [];
            if (data_get($state, 'engine.wake_boot_pending') !== true) {
                return;
            }
            if (! ExecutorFence::handsToBoot($operation->executor_result)
                || ($state['swamp_run_id'] ?? null) !== 'engine-'.$operation->id || ! is_array($state['executor_native_swamp_start'] ?? null)) {
                throw new RuntimeException('engine.instance_outcome_invalid');
            }
            $engine = ValidatedData::object($state['engine']);
            unset($state['swamp_run_id'], $engine['wake_boot_pending']);
            $state['engine'] = $engine;
            $state = [...$state, ExecutorWake::State => true, ExecutorWake::Recovery => true, ExecutorWake::CompletionState => 'delivered',
                'swamp_start' => $state['executor_native_swamp_start'], 'executor_recovery_queued_at' => now()->timestamp,
                'executor_swamp_recovery_at_ms' => now()->getTimestampMs()];
            app(OperationStore::class)->change($operation, ['status' => OperationStatus::Queued, 'state' => $state]);
            app(SwampDispatch::class)->retry($operation);
        });
    }

    public function observePowerJournal(int $id, string $kind): void
    {
        if (! in_array($kind, ['instance.sleep', 'instance.wake'], true)) {
            return;
        }
        $action = $kind === 'instance.sleep' ? 'sleep' : 'wake';
        $operation = Operation::query()->findOrFail($id);
        $nonce = data_get($operation->state, 'engine.'.$action.'_nonce');
        $signed = data_get($operation->state, ExecutorFence::Signed.'.'.$action);
        $step = OperationEngineStep::query()->where('operation_id', $id)->where('name', $action)->where('status', 'sent')->first();
        $due = $step?->resend_at_ms;
        if (! is_int($due) || now()->getTimestampMs() < $due || ! is_string($nonce)
            || ! is_array($signed) || ! is_int($signed['signed_ms'] ?? null) || ! is_int($signed['expires_ms'] ?? null)) {
            return;
        }
        try {
            $found = $action === 'sleep'
                ? app(SignedExecutorJournal::class)->find($step->node_id, $id.':sleep', $action, $step->target,
                    $signed['signed_ms'], $signed['expires_ms'])
                : app(ExecutorJournalLookup::class)->find($operation, $action,
                    $signed['expires_ms'] - ExecutorOrderSigner::ExpiresAfterMs, $signed['signed_ms']);
            $observed = is_array($found) ? ['state' => 'receipt', 'line' => $found] : ['state' => $found];
        } catch (Throwable $exception) {
            report($exception);
            $observed = ['state' => 'unknown'];
        }
        // A receipt that committed during SSH must keep its terminal state and its original attempt.
        DB::transaction(static function () use ($id, $action, $nonce, $due, $observed): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($id);
            $state = $current->state ?? [];
            if ($current->executor_result !== null || data_get($state, 'engine.'.$action.'_nonce') !== $nonce
                || ! OperationEngineStep::query()->where('operation_id', $id)->where('name', $action)
                    ->where('status', 'sent')->where('resend_at_ms', $due)->exists()) {
                return;
            }
            $state['engine'] = [...ValidatedData::object($state['engine']),
                $action.'_journal' => ['nonce' => $nonce, 'due_ms' => $due, ...$observed]];
            $current->forceFill(['state' => $state])->save();
        });
    }
}
