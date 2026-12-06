<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskCheck;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Projects a check's executor receipt onto the board. The Rust planner decided the check; this only records it. */
final readonly class TaskCheckProjection implements DirectOperationReceiptProjection
{
    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (! $current->status->terminal() && RustReceiptPlan::owns($current)
                && is_array(data_get($current->state, 'engine.receipt_outcome'))) {
                $this->apply($current, app(RustTaskCheck::class)->outcome($current));
            }
        });
    }

    /**
     * Settles the check from its projected receipt outcome and records its row.
     *
     * @param  array<string,mixed>  $data
     */
    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            if ($operation->status->terminal()) {
                return $operation;
            }
            $result = ValidatedData::object($data['result'] ?? []);
            // Only a valid part table is kept: anything else, such as seconds beyond any float, reads as none and never stops settlement.
            if (array_key_exists('parts', $result)) {
                $result['parts'] = TaskHandoffs::parts($result['parts']);
            }
            $data['result'] = $result;
            if (in_array($data['status'] ?? null, ['failed', 'interrupted'], true) && is_string($result['error_code'] ?? null)) {
                $data['error_code'] = $result['error_code'];
            }
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if ($projected->status->terminal()) {
                self::record(TaskCheck::query()->findOrFail(ValidatedData::integer($operation->input['check_id'])),
                    $projected->status->value === 'cancelled' ? 'cancelled' : ($projected->status->value === 'failed' ? 'failed' : ($result['outcome'] ?? 'failed')), $result);
                if ($projected->status === OperationStatus::Succeeded && ($result['outcome'] ?? null) === 'passed' && ($operation->input['phase'] ?? null) === TaskCheckKind::Handoff->value) {
                    self::recordMode(ValidatedData::integer($operation->input['check_id']), $operation->target_id);
                }
                if ($projected->status !== OperationStatus::Cancelled) {
                    TaskHandoffs::delivery($projected, $result, $projected->status === OperationStatus::Succeeded && ($result['outcome'] ?? null) === 'passed');
                }
                if (is_string($result['subtask_start_commit'] ?? null)) {
                    Task::query()->whereKey($operation->input['subtask'])->whereNull('subtask_start_commit')->update(['subtask_start_commit' => $result['subtask_start_commit']]);
                }
            }

            return $projected;
        });
    }

    /**
     * A passed handoff check of a task copy's group records the mode in effect now (docs/reference/tasks.md#where-the-mode-comes-from):
     * only a check that recorded `pr_when_done` lets Orbit publish by itself, so a later change of the Project or the Gateway setting
     * never publishes work that was done before it. An invalid Gateway setting records no mode rather than failing the check.
     */
    private static function recordMode(int $check, int $group): void
    {
        $owner = Task::topLevel()->with('project', 'taskable')->find($group);
        if (! $owner instanceof Task || TaskInstanceWorkspace::forGroup($owner) === null) {
            return;
        }
        try {
            $mode = TaskPrModeChoice::of($owner)->mode;
        } catch (ResourceOperationException) {
            return;
        }
        TaskCheck::query()->whereKey($check)->update(['pr_mode' => $mode->value]);
    }

    /**
     * Writes what a check found onto its row.
     *
     * @param  array<string,mixed>  $result
     */
    public static function record(TaskCheck $check, mixed $status, array $result): void
    {
        $check->update([
            'status' => $status,
            'head_before' => $result['head_before'] ?? '', 'tree_before' => $result['tree_before'] ?? '',
            'head_after' => $result['head'] ?? null, 'tree_after' => $result['tree'] ?? null,
            'exit_code' => $result['exit_code'] ?? null, 'changed_paths' => $result['changed_paths'] ?? [],
            'output' => $result['output'] ?? '', 'failed_step' => $result['failed_step'] ?? null,
            'deliverable_evidence' => $result['evidence'] ?? null, 'parts' => is_array($result['parts'] ?? null) ? $result['parts'] : null, 'commit_sha' => $result['commit'] ?? null,
            'merge_facts' => is_array($result['merge'] ?? null) ? $result['merge'] : null,
            'finished_at' => now(),
        ]);
    }
}
