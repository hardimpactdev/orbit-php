<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationStartRefusal;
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
final readonly class InstanceUnregisterProjection implements DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationStartRefusal
{
    public function __construct(private DevelopmentInstanceDestroyProjection $destroy) {}

    public function input(Operation $operation): array
    {
        $input = $operation->input;
        $native = ValidatedData::object($input['native_destroy']);
        $processes = array_map(static fn (array $process): array => Arr::only($process, ['process_id', 'runtime', 'name', 'on_demand', 'vite']),
            InstanceLifecycleInput::members(['members' => ValidatedData::object($native['native_runtime'])['processes']]));
        $hibernation = DevelopmentInstanceDestroyProjection::hibernationFiles($input);
        $units = array_map(static fn (array $process): string => '/etc/systemd/system/'.ValidatedData::string($process['name']),
            array_values(array_filter($processes, static fn (array $process): bool => $process['runtime'] === 'systemd')));

        return ['intent' => [
            ...Arr::only($input, ['removal_id', 'node_id', 'instance_id', 'project_id', 'name', 'additional_route_ids', 'route_withdrawn']),
            'members' => array_map(static fn (array $member): array => Arr::only($member, ['instance_id', 'route_id']), InstanceLifecycleInput::members($input)),
            'ssh_execution' => $native['ssh_execution'],
            'route_mutations' => $native['route_mutations'],
            'processes' => $processes,
            'hibernation' => $hibernation,
            'check_paths' => [...$units, ...array_column($hibernation, 'path')],
        ], 'execution_secrets' => ValidatedData::object($native['execution_secrets'])];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return $this->destroy->apply($operation, $data);
    }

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
            $saved = ValidatedData::object($removal->native_intent);
            $manifest = ValidatedData::object($saved['rust_unregister'] ?? null);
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
            $removal->update(['unregister_progress' => [...$progress, 'complete' => array_values(array_unique($complete))]]);
            $success = $status === 'succeeded';
            $code = match ($status) {
                'succeeded' => null,
                'cancelled' => 'operation.cancelled',
                default => 'instance.removal_incomplete',
            };
            $result = ['removed' => $success, ...Arr::only($current->input, ['retained_git_path', 'retained_git_at'])];
            if (! $success) {
                $result += ['failed_step' => $outcome['failed_step'] ?? 'Runtime cleanup', 'error_code' => $code];
            }
            $run = new EngineRun($current->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $this->applyRust($current, [...$run->times(), 'status' => $status,
                'error_code' => $code, 'result' => $result]);
        });
    }

    public function refused(Operation $operation): void
    {
        $this->destroy->refused($operation);
    }
}
