<?php

declare(strict_types=1);

namespace App\Actions\Operations;

use App\Domain\Engine\Engine;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Instances\DevelopmentInstanceCreateProjection;
use App\Domain\Instances\InstanceCompleteProjection;
use App\Domain\Instances\Power\ExecutorFence;
use App\Domain\Instances\Power\ExecutorWake;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Instances\RustPhpIndex;
use App\Domain\Nodes\NodeRoleRelocateProjection;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationLateResult;
use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RetiredOperationSettlement;
use App\Domain\Projects\ProjectRustSettlement;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskCheckBase;
use App\Domain\Tasks\TaskEnd;
use App\Models\Operation;
use App\Models\TaskPullRequestMergeQueue;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;

use function Illuminate\Support\defer;

/** Cancels unstarted intent; a bound native workflow owns its terminal result, and Swamp stops it. */
final readonly class CancelOperationAction
{
    public function __construct(private OperationStore $store) {}

    public function execute(Operation $operation, bool $targetEnding = false): Operation
    {
        DB::transaction(function () use ($operation): void {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            abort_if(in_array($operation->kind, Operation::PrivateHistoricalKinds, true), 404);
            if ($operation->status->terminal() || ProjectRustSettlement::hasCompletedProvider($operation)) {
                return;
            }
            if ($operation->kind === 'database.write' && Engine::owns($operation)) {
                if ($operation->cancel_requested_at === null) {
                    $this->store->change($operation, ['cancel_requested_at' => now()]);
                    DB::afterCommit(static fn () => app(Engine::class)->cancel($operation));
                }

                return;
            }
            if (ExecutorFence::holds($operation)) {
                throw new ResourceOperationException('executor.already_started', 'The signed power action has started and cannot be cancelled.', 409);
            }
            // A task copy's cancel has no run of its own to stop: its copy's destroy ends it, and a stop request would reach nothing.
            if (TaskEnd::waitsForDestroy($operation)) {
                throw new ResourceOperationException('tasks.cancel_waits_for_destroy', 'This cancel ends when its task copy\'s destroy ends; it cannot be stopped.', 409,
                    details: ['operation_id' => $operation->result['destroy_operation_id'] ?? null]);
            }
            if (in_array($operation->status, [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting], true)
                && (RustInstanceAdmission::completeUnclaimed($operation) || RustPhpIndex::unclaimed($operation)
                    || (! isset($operation->state['swamp_run_id']) && ($operation->attempts === 0
                        || (ExecutorWake::owns($operation) && ! isset($operation->state[ExecutorWake::PublishedAt])))))
                && ! ($operation->status === OperationStatus::Running && isset($operation->state['swamp_start']))) {
                $waitingCheck = TaskCheckBase::waits($operation);
                $provisioning = $operation->kind === 'instance.create'
                    ? ValidatedData::object($operation->input['direct_provisioning'] ?? []) : [];
                $recovery = is_array($container = $provisioning['container'] ?? null)
                    && ($provisioning['already_active'] ?? false) !== true
                    ? app(DevelopmentInstanceCreateProjection::class)->recovery($operation, ValidatedData::object($container)) : null;
                // A completion cancelled before its run keeps the clone for a retry, as a cancelled run does.
                $recovery = $operation->kind === 'instance.complete' ? InstanceCompleteProjection::cancelledBeforeRun($operation) : $recovery;
                NodeRoleRelocateProjection::cancelledBeforeRun($operation);
                if (DirectOperation::owns($operation) && ($projection = app(DirectOperation::class)->projection($operation)) instanceof DirectOperationLateResult) {
                    $projection->neverRan($operation);
                }
                $this->store->change($operation, ['cancel_requested_at' => $operation->cancel_requested_at ?? now(),
                    'status' => OperationStatus::Cancelled, 'finished_at' => now(), 'error_code' => null,
                    'current_step' => null, 'failed_step' => null, 'lock_key' => null,
                    ...($recovery === null ? [] : ['result' => [...($operation->result ?? []), 'recovery' => $recovery]])]);
                // A handoff check that waits for its base sync takes the sync with it.
                if ($waitingCheck) {
                    app(TaskCheckBase::class)->cancelled($operation);
                }
                if ($operation->kind === OperationKinds::TasksPrMerge) {
                    TaskPullRequestMergeQueue::query()
                        ->where('operation_id', $operation->id)
                        ->where('status', TaskPullRequestMergeQueue::Pending)
                        ->update(['status' => TaskPullRequestMergeQueue::Cancelled, 'reconciled_at' => now()]);
                }
            } elseif ($operation->cancel_requested_at === null) {
                $this->store->change($operation, ['cancel_requested_at' => now()]);
                if (RustLocalOperation::owns($operation)) {
                    DB::afterCommit(static fn () => app(Engine::class)->cancel($operation));
                }
            }
        });

        $operation->refresh();
        if (RustLocalOperation::owns($operation) || ($operation->kind === 'database.write' && Engine::owns($operation))) {
            return $operation;
        }
        // A kind that left the registry has no run to stop and no reconciler read: the request ends it here.
        if (! $operation->status->terminal() && RetiredOperationSettlement::retired($operation)) {
            return app(RetiredOperationSettlement::class)->settle($operation);
        }
        // A bound run, or one the Gateway timed out that may still be going: the request is recorded (again, so an earlier request whose
        // forward window has closed cannot swallow it) and the caller gets its answer. Swamp is asked after the response, through the
        // one send path and its rule; while a database copy runs that path holds it, and the reconciler stays the retry.
        if ((! $operation->status->terminal() && isset($operation->state['swamp_run_id'])) || app(NativeRunCancellation::class)->outlivesTimeout($operation)) {
            $cancellation = app(NativeRunCancellation::class);
            if ($cancellation->request($operation, again: true, reconcile: false)) {
                defer(static function () use ($operation, $cancellation): void {
                    try {
                        $cancellation->forward($operation);
                    } catch (ResourceOperationException $exception) {
                        Log::warning('operation.cancel_forward_deferred', ['operation_id' => $operation->id, 'error_code' => $exception->errorCode]);
                    }
                }, always: true);
            }
        }

        return $operation;
    }
}
