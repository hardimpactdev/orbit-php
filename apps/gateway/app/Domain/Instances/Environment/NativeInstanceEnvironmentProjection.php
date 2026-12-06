<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Settles `instance.sync_environment` from the engine's receipts: key names and file statuses, never a value. */
final readonly class NativeInstanceEnvironmentProjection implements DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || $current->kind !== RustInstanceEnvironmentSync::Kind || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('engine.environment_outcome_invalid');
            }
            $result = [];
            $code = null;
            if (isset($current->input['production_control'])) {
                [$code, $result] = $this->releaseOutcome($current, $engine, $outcome, $status);
            } elseif ($status === 'succeeded') {
                $testing = ValidatedData::object($current->input['direct_environment'])['testing'] !== null;
                foreach ([RustInstanceEnvironmentSync::Write => 'environment_write', ...($testing ? [RustInstanceEnvironmentSync::WriteTesting => 'testing_write'] : [])] as $name => $field) {
                    $write = OperationEngineStep::query()->where('operation_id', $current->id)
                        ->where('name', $name)->where('action', 'file.ensure')->where('status', 'done')->sole();
                    if (! in_array($write->output, ['0', '1'], true)) {
                        throw new RuntimeException('engine.environment_outcome_invalid');
                    }
                    $result[$field] = $write->output === '0' ? 'compliant' : 'applied';
                }
            } elseif ($status === 'failed') {
                $refresh = OperationEngineStep::query()->where('operation_id', $current->id)->where('status', 'failed')
                    ->where('name', 'like', RustInstanceEnvironmentSync::Refresh.'%')->exists();
                $code = ($outcome['timed_out'] ?? false) === true ? 'operation.timed_out' : ($refresh ? 'env.runtime_refresh_failed' : 'operation.native_failed');
            }
            $this->apply($current, [
                ...(new EngineRun($current->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $code, 'result' => $result,
            ]);
        });
    }

    /**
     * The serving release's planner result, or on a failure its code and which `.env` files the run wrote: nothing is rolled
     * back, so the result names each written and each unwritten file, and a rerun converges.
     *
     * @param  array<string,mixed>  $engine
     * @param  array<string,mixed>  $outcome
     * @return array{0:?string,1:array<string,mixed>}
     */
    private function releaseOutcome(Operation $operation, array $engine, array $outcome, ?string $status): array
    {
        if ($status === 'succeeded') {
            $receipt = ValidatedData::object($engine['receipt_result'] ?? []);

            return [null, ['receipt' => json_encode($receipt, JSON_THROW_ON_ERROR)]];
        }
        if ($status !== 'failed') {
            return [null, []];
        }
        $left = ValidatedData::object($engine['receipt_result'] ?? []);
        $paths = static fn (mixed $list): array => array_values(array_filter(is_array($list) ? $list : [], is_string(...)));
        $failed = ValidatedData::nullableString($outcome['failed_step'] ?? null) ?? '';
        $code = ValidatedData::nullableString($outcome['error_code'] ?? null) ?? match (true) {
            ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
            str_starts_with($failed, 'keys-'), str_starts_with($failed, 'testing-file-') => 'env.file_unsafe',
            $failed === 'config-cache', $failed === 'restart-web', str_starts_with($failed, 'unit-'), str_starts_with($failed, 'restart-') => 'env.runtime_refresh_failed',
            str_starts_with($failed, 'write-') => 'env.write_failed',
            default => 'deployment.live_control_unavailable',
        };

        return [$code, ['written' => $paths($left['written'] ?? []), 'unwritten' => $paths($left['unwritten'] ?? []),
            'failed_step' => $failed === '' ? null : $failed]];
    }

    /** @param array<string,mixed> $data */
    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $wasTerminal = $operation->refresh()->status->terminal();
            [$code, $result] = $this->outcome($operation, $data);
            if ($code !== null && ($data['status'] ?? null) === OperationStatus::Succeeded->value) {
                $data['status'] = OperationStatus::Failed->value;
            }
            $projected = $this->direct->project($operation, [...$data, 'error_code' => $code], $result);
            if (! $wasTerminal && ($data['status'] ?? null) === OperationStatus::Succeeded->value) {
                $instance = Instance::query()->findOrFail($operation->target_id);
                $keys = ValidatedData::stringList(ValidatedData::object($operation->input['direct_environment'])['keys']);
                sort($keys, SORT_STRING);
                $instance->forceFill(['environment_owned_keys' => array_values(array_unique($keys)),
                    'environment_runtime_pending_at' => null])->saveOrFail();
            }

            return $projected;
        });
    }

    /** The public result and error code, from the plan and the file behavior's status of each file; never a value.
     * @param  array<string,mixed>  $data
     * @return array{0:?string,1:array<string,mixed>}
     */
    private function outcome(Operation $operation, array $data): array
    {
        $run = ValidatedData::object($data['result'] ?? []);
        $plan = ValidatedData::object($operation->input['direct_environment']);
        $status = $data['status'] ?? null;
        $steps = is_array($run['steps'] ?? null) ? $run['steps'] : [];
        if (in_array($status, [OperationStatus::Failed->value, OperationStatus::Interrupted->value], true)) {
            $refresh = array_filter($steps, static fn (mixed $step, int|string $name): bool => str_starts_with((string) $name, 'Refresh the runtime')
                && is_array($step) && ($step['status'] ?? null) === 'failed', ARRAY_FILTER_USE_BOTH);
            $code = $refresh !== [] ? 'env.runtime_refresh_failed'
                : ValidatedData::nullableString($data['error_code'] ?? null) ?? 'operation.native_failed';

            return [$code, ['error_code' => $code, ...array_intersect_key($run, array_flip(['written', 'unwritten', 'failed_step']))]];
        }
        if ($status !== OperationStatus::Succeeded->value) {
            return [ValidatedData::nullableString($data['error_code'] ?? null), []];
        }
        $keys = ValidatedData::stringList($plan['keys']);
        $testing = $plan['testing'] === null ? null : ValidatedData::object($plan['testing']);
        $runtime = $plan['runtime'] === null ? null : ValidatedData::object($plan['runtime']);
        if (isset($operation->input['production_control'])) {
            $receipt = json_decode(is_string($run['receipt'] ?? null) ? $run['receipt'] : '', true);
            if (! is_array($receipt) || ($receipt['instance_id'] ?? null) !== $operation->target_id
                || ($receipt['release'] ?? null) !== ValidatedData::object($operation->input['production_control'])['release']
                || ! is_bool($receipt['environment_changed'] ?? null) || ! is_array($receipt['restarted_process_ids'] ?? null)) {
                return ['env.selection_invalid', ['error_code' => 'env.selection_invalid']];
            }

            return [null, ['instance_id' => $operation->target_id, 'keys' => $keys, 'key_count' => count($keys),
                'environment_changed' => $receipt['environment_changed'], 'changed' => $receipt['environment_changed'] || ($receipt['testing_status'] ?? null) === 'written',
                'testing_status' => $receipt['testing_status'] ?? null, 'test_database' => $testing['test_database'] ?? null,
                'runtime_refresh' => 'refreshed', 'restarted_process_ids' => $receipt['restarted_process_ids'],
                'written' => is_array($receipt['written'] ?? null) ? array_values($receipt['written']) : []]];
        }
        $environmentChanged = ($run['environment_write'] ?? null) !== 'compliant';
        $testingStatus = is_string($plan['testing_skipped'] ?? null) ? $plan['testing_skipped']
            : ($testing === null ? null : (($run['testing_write'] ?? null) === 'compliant' ? 'unchanged' : 'written'));

        return [null, ['instance_id' => $operation->target_id, 'changed' => $environmentChanged || $testingStatus === 'written',
            'keys' => $keys, 'key_count' => count($keys), 'test_database' => $testing['test_database'] ?? null,
            'environment_changed' => $environmentChanged, 'testing_status' => $testingStatus,
            'runtime_refresh' => $runtime === null ? 'skipped_development' : ($runtime['config'] === null ? 'skipped_no_php_version' : 'refreshed'),
            'restarted_process_ids' => $runtime === null ? [] : array_map(static fn (mixed $process): int => ValidatedData::integer(ValidatedData::object($process)['id']), array_values(is_array($runtime['processes']) ? $runtime['processes'] : []))]];
    }
}
