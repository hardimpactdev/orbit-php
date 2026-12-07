<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\InstanceRemoval;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/**
 * The unregister run's intent: the Route withdrawal, the Processes and the hibernation files of destroy, and nothing of the
 * source, teardown, databases or Git. The terminal projection is destroy's: one record deletion for both kinds.
 */
final readonly class InstanceUnregisterProjection implements DirectOperationReceiptProjection
{
    public function __construct(private DevelopmentInstanceDestroyProjection $destroy) {}

    /** @param array<string, mixed> $data */
    public function applyRust(Operation $operation, array $data): Operation
    {
        return $this->destroy->applyRustUnregister($operation, $data);
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? null);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? null);
            $status = ValidatedData::string($outcome['status']);
            $removal = InstanceRemoval::query()->lockForUpdate()->findOrFail(ValidatedData::string($current->input['removal_id']));
            $manifest = RustInstanceUnregister::savedManifest($removal) ?? throw InstanceUnregisterCleanup::conflict();
            $admitted = ValidatedData::object($current->input['rust_unregister'] ?? null);
            if (($manifest['digest'] ?? null) !== ($admitted['digest'] ?? null)
                || ($manifest['binding'] ?? null) !== ($admitted['binding'] ?? null)
                || data_get($manifest, 'binding.instance') !== $current->target_id
                || data_get($manifest, 'binding.node') !== $current->node_id
                || data_get($manifest, 'binding.source_digest') !== $removal->inventory_digest
                || data_get($manifest, 'binding.removal') !== $removal->id) {
                throw InstanceUnregisterCleanup::conflict();
            }
            $done = OperationEngineStep::query()->where('operation_id', $current->id)->where('status', 'done')->pluck('name')->all();
            $progress = $removal->unregister_progress ?? [];
            $complete = ValidatedData::stringList($progress['complete'] ?? []);
            foreach (ValidatedData::object($current->input['unregister_groups']) as $name => $last) {
                if (in_array($last, $done, true)) {
                    $complete[] = $name;
                }
            }
            $routeNodes = ValidatedData::integerList(data_get($manifest, 'binding.routes.dns', []));
            $routeNodes = array_unique([...$routeNodes, ...ValidatedData::integerList(array_keys((array) data_get($manifest, 'binding.routes.serving', [])))]);
            $routeDone = array_all($routeNodes, static fn (int $node): bool => in_array("route-node-{$node}", $complete, true));
            $removal->update(['unregister_progress' => [...$progress, 'complete' => array_values(array_unique($complete))],
                ...($routeNodes !== [] && $routeDone && $removal->route_withdrawn_at === null ? ['route_withdrawn_at' => now()] : [])]);
            $success = $status === 'succeeded';
            $failedStep = $outcome['failed_step'] ?? null;
            $routeFailure = is_string($failedStep) && str_starts_with($failedStep, 'route-');
            $code = match ($status) {
                'succeeded' => null,
                'cancelled' => 'operation.cancelled',
                default => $routeFailure ? 'route.withdrawal_failed' : 'instance.removal_incomplete',
            };
            $result = ['removed' => $success, ...Arr::only($current->input, ['retained_git_path', 'retained_git_at'])];
            if (! $success) {
                $result += ['failed_step' => $failedStep ?? 'Runtime cleanup', 'error_code' => $code];
                if ($routeFailure) {
                    $result['withdrawal_error_code'] = OperationEngineStep::query()->where('operation_id', $current->id)
                        ->where('name', $failedStep)->value('error_code');
                }
            }
            $run = new EngineRun($current->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            if ($success && $routeNodes !== [] && ! $routeDone && $removal->route_withdrawn_at === null) {
                throw InstanceUnregisterCleanup::conflict();
            }
            $this->applyRust($current, [...$run->times(), 'status' => $status,
                'error_code' => $code, 'result' => $result]);
        });
    }
}
