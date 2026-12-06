<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskCheck;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

/**
 * The base of a handoff check of a task copy on the executor (docs/reference/tasks.md#the-handoff-check-merges-main-first): the
 * check admits a child `tasks.sync` of the copy, which brings the default branch in through the copy's Node mirror exactly as
 * `task:sync` does, and waits for it without the copy's lock. When the sync ends, the check takes the copy's lock and binds its
 * own plan: a succeeded sync merges the default head; a failed one checks the tree as it is (`base: unavailable`). A cancel of the
 * waiting check cancels its sync. The sync is admitted once with the check, so a resumed or replayed check reuses it.
 */
final readonly class TaskCheckBase
{
    public function __construct(private StartOperationAction $start, private OperationIdempotency $idempotency) {}

    /**
     * Records the check, open and without the copy's lock, with the sync it admitted in the same transaction. The group's lock key
     * refuses a busy group as a run would.
     *
     * @param  array<string,mixed>  $intent
     */
    public function admit(Task $group, array $intent, string $caller, ?string $request): Operation
    {
        $node = ValidatedData::integer($intent['node_id']);
        $sync = fn (): Operation => $this->start->execute(OperationKinds::TasksSync, OperationKinds::TaskGroupTarget, $group->id, $node,
            app(TaskSyncIntent::class)->capture($group), $caller, null);

        return $this->start->record(OperationKinds::TasksCheck, OperationKinds::TaskGroupTarget, $group->id, $node, $intent, [], $caller, $request,
            OperationStore::lockKey('task_group', $group->id),
            fn (): array => ['base_operation_id' => $this->idempotency->suspended($sync)->id], open: true);
    }

    /**
     * A handoff without a base, because the Project has no GitHub repository or no valid default branch: as Swamp skipped its base
     * step, the check binds its plan at admission, takes the copy's lock, admits no sync, and checks the tree as it is.
     *
     * @param  array<string,mixed>  $intent
     */
    public function withoutBase(Task $group, array $intent, string $caller, ?string $request): Operation
    {
        $intent = [...$intent, 'base_state' => 'none'];
        $operation = $this->start->execute(OperationKinds::TasksCheck, OperationKinds::TaskGroupTarget, $group->id, ValidatedData::integer($intent['node_id']),
            $intent, $caller, $request, lockKey: OperationStore::lockKey('instance', ValidatedData::integer($intent['instance_id'])), start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }
        $plan = app(RustTaskCheck::class)->handoff($intent, $operation->id)
            ?? throw new ResourceOperationException('tasks.executor_unavailable', 'The Node cannot run this task check.', 409);
        app(OperationStore::class)->change($operation, ['input' => [...$intent, 'plan' => $plan]]);
        app(RustReceiptPlan::class)->bind($operation->refresh(), [], dynamic: true, promoted: true);

        return $operation;
    }

    /** A check that waits for its base sync, before its plan is bound. Its sync's budget bounds it (OperationRunBudgets). */
    public static function waits(Operation $operation): bool
    {
        return $operation->kind === OperationKinds::TasksCheck && ! $operation->status->terminal()
            && is_int($operation->result['base_operation_id'] ?? null) && ! isset($operation->state['engine']);
    }

    /** Every end of a `tasks.sync` reaches here (OperationStore::change): the check that admitted it binds its plan. */
    public function syncEnded(Operation $sync): void
    {
        $check = Operation::query()->where('kind', OperationKinds::TasksCheck)->where('target_type', OperationKinds::TaskGroupTarget)
            ->where('result->base_operation_id', $sync->id)->lockForUpdate()->first();
        if ($check !== null && self::waits($check)) {
            $this->bind($check, $sync);
        }
    }

    /** Binds each waiting check whose sync another worker ended (ReconcileSwampOperations). */
    public function sweep(): void
    {
        Operation::query()->where('kind', OperationKinds::TasksCheck)->whereNotIn('status', OperationStatus::terminalValues())
            ->whereNotNull('result->base_operation_id')->lazyById()->each(function (Operation $waiting): void {
                DB::transaction(function () use ($waiting): void {
                    $check = Operation::query()->lockForUpdate()->findOrFail($waiting->id);
                    $sync = Operation::query()->whereKey(ValidatedData::integer($check->result['base_operation_id'] ?? 0))->first();
                    if (self::waits($check) && $sync !== null && $sync->status->terminal()) {
                        $this->bind($check, $sync);
                    }
                });
            });
    }

    /** A cancelled waiting check cancels its sync, which then ends without a plan to bind, and its check row. */
    public function cancelled(Operation $check): void
    {
        $sync = Operation::query()->whereKey(ValidatedData::integer($check->result['base_operation_id'] ?? 0))->first();
        TaskCheckProjection::record(TaskCheck::query()->findOrFail(ValidatedData::integer($check->input['check_id'])), 'cancelled', []);
        if ($sync !== null && ! $sync->status->terminal()) {
            DB::afterCommit(static fn () => app(CancelOperationAction::class)->execute($sync));
        }
    }

    private function bind(Operation $check, Operation $sync): void
    {
        $intent = ValidatedData::object($check->input);
        $base = $sync->status === OperationStatus::Succeeded
            ? ['base_state' => 'merged']
            : ['base_state' => 'unavailable', 'base_reason' => $sync->error_code ?? 'operation.'.$sync->status->value];
        $store = app(OperationStore::class);
        $fence = OperationStore::lockKey('instance', ValidatedData::integer($intent['instance_id']));
        try {
            $plan = app(RustTaskCheck::class)->handoff([...$intent, ...$base], $check->id);
            if ($plan === null) {
                throw new RuntimeException('tasks.executor_unavailable');
            }
            // The copy's lock, as a check that binds at admission takes it; a writer that took the copy meanwhile refuses the check.
            if (Operation::query()->where('lock_key', $fence)->whereKeyNot($check->id)->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
                throw new RuntimeException('operation.target_busy');
            }
            $store->change($check, ['lock_key' => $fence, 'input' => [...$intent, ...$base, 'plan' => $plan]]);
            app(RustReceiptPlan::class)->bind($check->refresh(), [], dynamic: true, promoted: true);
        } catch (Throwable $exception) {
            $code = $exception->getMessage() === 'tasks.executor_unavailable' ? 'tasks.executor_unavailable' : 'operation.target_busy';
            $store->change($check, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => $code, 'lock_key' => null,
                'result' => [...$check->result ?? [], 'base' => $base['base_state'], 'error_code' => $code]]);
            TaskCheckProjection::record(TaskCheck::query()->findOrFail(ValidatedData::integer($intent['check_id'])), 'failed', ['error_code' => $code]);
        }
    }
}
