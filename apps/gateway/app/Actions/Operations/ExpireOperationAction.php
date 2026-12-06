<?php

declare(strict_types=1);

namespace App\Actions\Operations;

use App\Domain\Engine\Engine;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Firewall\FirewallEngineFlow;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentImportProjection;
use App\Domain\Instances\Power\ExecutorFence;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Nodes\PeerConfigurationFence;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationLateResult;
use App\Domain\Operations\DirectOperationTimeout;
use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Operations\OperationOverdueAlerts;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Projects\ProjectRustSettlement;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Records Gateway budget expiry and a cancel request, and asks Swamp to stop the bound run; Swamp ends it. */
final readonly class ExpireOperationAction
{
    public function execute(Operation $operation): Operation
    {
        if (RustLocalOperation::owns($operation)) {
            return $operation;
        }
        $deadline = OperationRunBudgets::deadline($operation);
        if ($operation->status->terminal() || $deadline === null || $deadline->isFuture() || Engine::requiresReceipt($operation)
            || (! DirectOperation::owns($operation) && ! FirewallEngineFlow::owns($operation)
                && ! NativeInstanceEnvironmentImportProjection::owns($operation))) {
            return $operation;
        }

        return DB::transaction(function () use ($operation): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (RustLocalOperation::owns($current)) {
                return $current;
            }
            $deadline = OperationRunBudgets::deadline($current);
            if ($current->status->terminal() || $deadline === null || $deadline->isFuture() || Engine::requiresReceipt($current) || ProjectRustSettlement::hasCompletedProvider($current)) {
                return $current;
            }
            $state = $current->state ?? [];
            $unclaimedComplete = RustInstanceAdmission::completeUnclaimed($current);
            $overdue = ! $unclaimedComplete && isset($state['swamp_run_id']) && ! isset($state['overdue_since']);
            $overdueSince = $deadline->toIso8601ZuluString('microsecond');
            if ($overdue) {
                $state['overdue_since'] = $overdueSince;
            }
            $failure = $state['native_failure'] ?? null;
            $step = is_array($failure) && is_string($failure['failed_step'] ?? null) ? $failure['failed_step']
                : ($current->failed_step ?? $current->current_step);
            $seconds = OperationRunBudgets::seconds($current);
            $state['native_timeout'] = ['budget_seconds' => $seconds, 'deadline' => $deadline->toISOString()];
            // What reopen() restores when the bound run turns out to have met its budget.
            $state['native_timeout_restore'] = ['cancel_requested' => $current->cancel_requested_at !== null,
                'native_failure' => is_array($failure) && is_string($failure['detail'] ?? null)];
            if (! is_array($failure) || ! is_string($failure['detail'] ?? null)) {
                $state['native_failure'] = ['failed_step' => $step,
                    'detail' => "The Operation exceeded its {$seconds}-second run budget.", 'stderr_recorded' => false];
            }
            app(OperationStore::class)->change($current, [
                'status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => 'operation.timed_out',
                'cancel_requested_at' => $current->cancel_requested_at ?? now(),
                'current_step' => null, 'failed_step' => $step, 'state' => $state,
                'result' => [...($current->result ?? []), 'error_code' => 'operation.timed_out'],
            ]);
            $projection = DirectOperation::owns($current) ? app(DirectOperation::class)->projection($current) : null;
            if ($projection instanceof DirectOperationTimeout) {
                $projection->timedOut($current);
            }
            // A run that outlives its Operation holds its behavior locks and its SSH session; a dead VM would hold them forever.
            if ($unclaimedComplete) {
                DB::afterCommit(fn () => $this->releaseUnclaimedComplete($current->id));
            } else {
                app(NativeRunCancellation::class)->request($current);
            }
            if ($overdue) {
                app(OperationOverdueAlerts::class)->raise($current, $seconds, $overdueSince);
            }

            return $current;
        });
    }

    public function releaseUnclaimedComplete(int $id): void
    {
        DB::transaction(static function () use ($id): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($id);
            if (! self::awaitsSettlement($current) || ! RustInstanceAdmission::completeUnclaimed($current)
                || $current->lock_key !== OperationStore::lockKey('instance', $current->target_id)) {
                return;
            }

            $state = $current->state;
            $timeout = $state['native_timeout'] ?? null;
            if (! is_array($timeout)) {
                return;
            }
            $state['native_timeout'] = [...$timeout, 'no_run_verified_at' => now()->toISOString()];
            app(OperationStore::class)->change($current, ['lock_key' => null, 'state' => $state]);
        });
    }

    /** How long a timed-out Operation may hold its target while Swamp has not proven that its run ended. */
    public const int HoldMinutes = 60;

    /**
     * Frees the target of a timed-out Operation after `HoldMinutes` without proof that its run ended: a run that was asked to cancel an
     * hour ago and still has no terminal is lost, and a lost run must not hold its target for ever. Conn launch children and peer configuration
     * writers keep their holds until native settlement confirms the run stopped.
     * Returns how many it freed.
     */
    public function releaseStaleHolds(): int
    {
        $freed = 0;
        $stale = Operation::query()->where('status', OperationStatus::Failed)->where('error_code', 'operation.timed_out')->whereNotNull('lock_key')
            ->where(static fn ($query) => $query->whereNotIn('kind', PeerConfigurationFence::Kinds)->orWhereJsonLength('input->peer_configuration_nodes', 0))
            ->whereNull('state->conn_launch_owner')->where('finished_at', '<', now()->subMinutes(self::HoldMinutes))->pluck('id');
        foreach ($stale as $id) {
            DB::transaction(function () use ($id, &$freed): void {
                $current = Operation::query()->lockForUpdate()->whereKey($id)->firstOrFail();
                if (! self::awaitsSettlement($current) || (in_array($current->kind, PeerConfigurationFence::Kinds, true) && ($current->input['peer_configuration_nodes'] ?? null) !== []) || isset($current->state['conn_launch_owner'])) {
                    return;
                }
                $timeout = $current->state['native_timeout'] ?? [];
                app(OperationStore::class)->change($current, ['lock_key' => null,
                    'state' => [...($current->state ?? []), 'native_timeout' => [
                        ...(is_array($timeout) ? $timeout : []), 'native_terminal_status' => 'unproven',
                        'native_terminal_observed_at' => now()->toISOString(),
                    ]],
                ]);
                $freed++;
            });
        }

        return $freed;
    }

    /** Expired by the Gateway with no native terminal recorded yet; a lock-holding one also awaits settlement. */
    public static function expiredUnsettled(Operation $operation): bool
    {
        $timeout = $operation->state['native_timeout'] ?? null;

        return $operation->status === OperationStatus::Failed && $operation->error_code === 'operation.timed_out'
            && is_array($timeout) && ! isset($timeout['native_terminal_status']);
    }

    /** A timed-out native run may still finish after its target hold was released, or while its fence holds the target. */
    public static function needsTerminalReceipt(Operation $operation): bool
    {
        $timeout = $operation->state['native_timeout'] ?? null;

        return self::awaitsSettlement($operation) || ExecutorFence::awaitsRunEnd($operation) || ($operation->status === OperationStatus::Failed
            && $operation->error_code === 'operation.timed_out' && is_array($timeout)
            && ! isset($timeout['no_run_verified_at']) && in_array($timeout['native_terminal_status'] ?? null, [null, 'unproven'], true));
    }

    public static function awaitsSettlement(Operation $operation): bool
    {
        return $operation->status === OperationStatus::Failed && $operation->error_code === 'operation.timed_out' && $operation->lock_key !== null;
    }

    /**
     * Undo an expiry whose root was not bound yet, once its exact native terminal met the bound kind's budget.
     * The admission deadline (600 s) applies until the start reply binds the run; a slow reply must not turn a
     * run that met its budget into a failure. The caller then projects the terminal as usual.
     */
    public function reopen(Operation $operation, string $runId): Operation
    {
        return DB::transaction(function () use ($operation, $runId): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (! self::expiredUnsettled($current)) {
                return $current;
            }
            app(DirectOperation::class)->assertRun($current, $runId);
            $state = $current->state ?? [];
            $restore = is_array($state['native_timeout_restore'] ?? null) ? $state['native_timeout_restore'] : [];
            unset($state['native_timeout'], $state['native_timeout_restore']);
            if (($restore['native_failure'] ?? true) !== true) {
                unset($state['native_failure']);
            }
            $result = $current->result ?? [];
            unset($result['error_code']);
            app(OperationStore::class)->change($current, [
                'status' => OperationStatus::Running, 'finished_at' => null, 'error_code' => null, 'failed_step' => null,
                'cancel_requested_at' => ($restore['cancel_requested'] ?? true) === true ? $current->cancel_requested_at : null,
                'state' => $state, 'result' => $result,
            ]);

            return $current;
        });
    }

    /**
     * Called only after the shared reader verifies the exact terminal native root identity. An Operation under its signed-order fence
     * keeps its lock: the recorded end lets its durable receipt free it now (ExecutorFence::resolve), or the journal's next read.
     * A timed-out Operation's projection receives the run's terminal result (`[]` when unreadable) once, as the end is recorded.
     *
     * @param  array<string, mixed>  $result
     * @param  array<string, mixed>  $run
     */
    public function settle(Operation $operation, string $runId, string $status, array $result = [], array $run = []): Operation
    {
        if (! in_array($status, ['succeeded', 'failed', 'cancelled', 'interrupted'], true)) {
            throw new \LogicException('A target hold requires terminal native proof.');
        }

        $current = DB::transaction(function () use ($operation, $runId, $status, $result, $run): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (! self::needsTerminalReceipt($current)) {
                return $current;
            }
            app(DirectOperation::class)->assertRun($current, $runId);
            $projection = DirectOperation::owns($current) ? app(DirectOperation::class)->projection($current) : null;
            if ($current->error_code === 'operation.timed_out' && $projection instanceof DirectOperationLateResult) {
                $projection->late($current, $status, $result, $run);
            }
            $timeout = $current->state['native_timeout'] ?? [];
            app(OperationStore::class)->change($current, [...(ExecutorFence::awaitsRunEnd($current) ? [] : ['lock_key' => null]),
                'state' => [...($current->state ?? []), 'native_timeout' => [
                    ...(is_array($timeout) ? $timeout : []), 'native_terminal_status' => $status,
                    'native_terminal_observed_at' => now()->toISOString(),
                ]],
            ]);

            return $current;
        });
        ExecutorFence::resolve($current);

        return $current->refresh();
    }
}
