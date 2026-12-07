<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Firewall\FirewallEngineFlow;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Instances\RustInstanceDestroy;
use App\Domain\Instances\RustInstanceFleet;
use App\Domain\Instances\RustInstanceSettlement;
use App\Domain\Nodes\RustNodeSshPlan;
use App\Domain\Nodes\RustWorkerKnownHosts;
use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Operations\OperationBroadcaster;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Tasks\TaskSyncEngineFlow;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Infrastructure\Swamp\NativeStepFailure;
use App\Jobs\Operations\PromoteRouteWrites;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use InvalidArgumentException;
use RuntimeException;
use Throwable;

/**
 * The Gateway state machine (ADR 0271; docs/reference/gateway-engine.md). An Operation is a set of steps. Nothing stays open
 * while a Node works: `advance` sends what can run, and every receipt, start event and deadline records what happened and
 * calls `advance` again. Each transition is one database transaction under the Operation's row lock; orders are published
 * after it commits. A re-sent step is safe: the executor answers a finished one with its stored result as a repeat.
 */
final readonly class Engine
{
    /** How long past its re-send time a sent step waits before the reconciler nudges it: its own deadline comes first. */
    private const int NudgeGraceMs = 30_000;

    /** How often an ended run's projection is tried before the Operation fails, and the first retry's delay, doubled each time. */
    private const int FinishAttempts = 3;

    private const int FinishBackoffMs = 2_000;

    /** The code and step of an Operation whose projection kept throwing. */
    public const string ProjectionFailed = 'engine.projection_failed';

    public const string ProjectionStep = 'projection';

    public function __construct(private MachineBus $bus, private EngineKinds $kinds, private OperationStore $operations, private RustEngineWorker $rustWorker) {}

    /**
     * Records the Operation's steps and publishes its start event. A receipt-bound run binds with the steps and its reconciler
     * retries an uncertain publish; other runs throw to the caller on a failed start.
     */
    public function start(Operation $operation, ?Closure $bind = null): void
    {
        $definition = $this->kinds->definition($operation->kind);
        $specs = $definition->steps($operation);
        $rustSync = $definition instanceof TaskSyncEngineFlow
            && $bind !== null
            && config()->boolean('orbit.rust_tasks_sync')
            && config()->string('orbit.rust_engine_socket') !== '';
        if ($rustSync) {
            $definition->publishRustCredential($operation, $this->bus);
        }
        $rustPlan = match (true) {
            $rustSync => TaskSyncEngineFlow::RustPlan,
            $bind !== null && RustInstanceDestroy::binds($operation) => RustInstanceDestroy::Plan,
            default => RustHostControl::admittedPlan($operation),
        };
        DB::transaction(function () use ($operation, $specs, $bind, $rustPlan): void {
            $bind?->__invoke();
            foreach ($specs as $spec) {
                OperationEngineStep::query()->firstOrCreate(['operation_id' => $operation->id, 'name' => $spec->name], [
                    'node_id' => $spec->node, 'action' => $spec->action, 'target' => $spec->target, 'after' => $spec->after,
                    'budget_ms' => $spec->budgetMs, 'resend_ms' => $spec->resendMs, 'on_failure' => $spec->onFailure, 'optional' => $spec->optional,
                    'success' => $spec->success,
                ]);
            }
            $state = $operation->refresh()->state ?? [];
            $state['engine'] = ['started_ms' => self::nowMs(), 'finished_ms' => null,
                ...($rustPlan !== null ? ['owner' => 'rust', 'plan' => $rustPlan] : [])];
            $this->operations->change($operation, ['state' => $state]);
        });
        $publish = function () use ($operation): void {
            try {
                $this->bus->publishStart($operation->id);
            } catch (Throwable $exception) {
                if (! self::requiresReceipt($operation) && ! isset(FirewallEngineFlow::Binding[$operation->kind])) {
                    throw $exception;
                }
                report($exception);
            }
        };
        if (RustHostControl::owns($operation) || isset(FirewallEngineFlow::Binding[$operation->kind])) {
            DB::afterCommit($publish);

            return;
        }
        $publish();
    }

    /**
     * A start event or a deadline from the `ENGINE` stream.
     *
     * @param  array<string, mixed>  $event
     */
    public function onEvent(string $subject, array $event): void
    {
        $operation = $event['operation'] ?? null;
        if (is_int($operation) && $operation > 0) {
            if ($subject === 'orbit.engine.start' && ($event['conn_cancel_promote_routes'] ?? false) === true) {
                PromoteRouteWrites::dispatch();

                return;
            }
            if ($subject === 'orbit.engine.start' && ($event['conn_native_cancel'] ?? false) === true) {
                $current = Operation::query()->find($operation);
                if ($current !== null && isset($current->state['native_cancel_requested_at'])) {
                    app(NativeRunCancellation::class)->forward($current);
                }

                return;
            }
            if ($this->finishRustProjection($operation)) {
                return;
            }
            if ($this->rustWorker->deliverIfOwned($operation, 'event', ['subject' => $subject, 'operation' => $operation])) {
                $this->finishRustProjection($operation);

                return;
            }
            $this->advance($operation, $subject === 'orbit.engine.deadline');
        }
    }

    /**
     * A receipt from a Node's executor: `{node, line}`, the line's `operation` being `<id>:<step>`.
     *
     * @param  array<string, mixed>  $receipt
     */
    public function onReceipt(array $receipt): void
    {
        $line = ValidatedData::object($receipt['line'] ?? []);
        $node = is_string($receipt['node'] ?? null) && ctype_digit($receipt['node']) ? (int) $receipt['node'] : ($receipt['node'] ?? 0);
        $identity = self::text($line['operation'] ?? null);
        if (! is_int($node)) {
            return;
        }
        $messageId = $receipt['message_id'] ?? null;
        $delivery = ['node' => $node, 'line' => $line, ...(is_string($messageId) ? ['message_id' => $messageId] : [])];
        // Wake keeps the decimal journal identity used by the same-row native boot.
        if (preg_match('/\A([1-9][0-9]*)\z/D', $identity, $match) === 1) {
            $this->rustWorker->deliverIfOwned((int) $match[1], 'receipt', $delivery, kind: 'instance.wake');

            return;
        }
        if (preg_match('/\A(\d+):([A-Za-z0-9._-]{1,100})\z/D', $identity, $match) !== 1) {
            return;
        }
        $operationId = (int) $match[1];
        if ($this->rustWorker->deliverIfOwned($operationId, 'receipt', $delivery)) {
            $this->finishRustProjection($operationId);

            return;
        }
        $repeat = null;
        DB::transaction(function () use ($operationId, $match, $node, $line, &$repeat): void {
            $operation = Operation::query()->whereKey($operationId)->lockForUpdate()->first();
            if ($operation === null || ! self::owns($operation)) {
                return;
            }
            $step = OperationEngineStep::query()->where('operation_id', $operationId)->where('name', $match[2])->lockForUpdate()->first();
            if ($step === null || $step->node_id !== $node) {
                return; // A receipt from another Node is not this step's.
            }
            // A receipt for a retired step still in flight settles nothing: the step fails as retired (retire).
            if (! self::retire($operation, $step, self::nowMs())) {
                $open = in_array($step->status, ['pending', 'sent'], true);
                self::record($step, $line, self::requiresReceipt($operation) ? $operation : null);
                $repeat = $open ? $this->repeat($operation, $step, $line) : null;
            }
        });
        if ($repeat !== null) {
            try {
                $this->bus->scheduleDeadline($operationId, $match[2], $repeat[0], $repeat[1]);
            } catch (Throwable $exception) {
                // The step keeps its time: the reconciler's nudge sends it once that time has passed.
                report($exception);
            }
        }
        $this->advance($operationId);
    }

    /**
     * Sends a polling Node step again (EngineRepeat): when the receipt just settled it and the flow names a time, the step goes back
     * to sent with that time as its resend, so its deadline sends the next order. A cancel or a receipt-bound run repeats nothing.
     * Answers the step's send count and the time to schedule, or null.
     *
     * @param  array<string, mixed>  $line
     * @return array{int, int}|null
     */
    private function repeat(Operation $operation, OperationEngineStep $step, array $line): ?array
    {
        $definition = $this->kinds->definition($operation->kind);
        if (! $definition instanceof EngineRepeat || $step->node_id === 0 || ! in_array($step->status, ['done', 'failed'], true)
            || $operation->cancel_requested_at !== null || self::requiresReceipt($operation)) {
            return null;
        }
        $at = $definition->againAtMs($operation, $step->name, $line, $this->run($operation->id));
        if ($at === null) {
            return null;
        }
        // The step keeps its last answer as its output while it waits, so the next order's input can follow from it.
        $step->update(['status' => 'sent', 'done_ms' => null, 'error_code' => null, 'error_detail' => null, 'resend_at_ms' => $at]);

        return [$step->sends, $at];
    }

    /**
     * Retirement stops only a new use of a retired action (RetiredActions): a step bound to one that is still pending or sent fails
     * with the kind's code, before a receipt, deadline or retry settles or resends it, so no later step unlocks. In a removal
     * (`EngineDefinition::DrainsRetired`) a step that was never published fails at once. A published one may still act on its Node: it keeps
     * its fence and is never resent, until its own terminal receipt or its drain time (drainMs), when it fails with the same
     * retryable code, so no claimed-but-undelivered or expired order strands the Operation. A step that
     * already ended stays as it ended, and every later step then decides its own outcome. A code may follow one field of the
     * Operation's intent (`[field => [value => code]]`), when the retired action failed differently by it. Answers whether it
     * failed the step.
     */
    private static function retire(Operation $operation, OperationEngineStep $step, int $now): bool
    {
        $retired = self::retiredCode($operation, $step);
        $drain = self::drainMs($operation, $step);
        if ($retired === null || ! in_array($step->status, ['pending', 'sent'], true) || ($drain !== null && $now < $drain)) {
            return false;
        }
        $step->update(['status' => 'failed', 'done_ms' => $now, 'resend_at_ms' => null, 'error_code' => $retired]);

        return true;
    }

    /** The code a step bound to a retired action of its kind ends with, or null for a current action. */
    private static function retiredCode(Operation $operation, OperationEngineStep $step): ?string
    {
        $retired = self::retiredActions($operation->kind)[$step->action] ?? null;
        if (is_array($retired)) {
            $field = (string) array_key_first($retired);
            $value = $operation->input[$field] ?? null;
            $retired = is_string($value) ? $retired[$field][$value] ?? null : null;
        }

        return is_string($retired) ? $retired : null;
    }

    /**
     * When a removal's retired step that was published stops waiting for its receipt (`EngineDefinition::DrainsRetired`): its first order's
     * expiry plus its budget. No resend is signed, so an order the old path claimed but never delivered, or that expired
     * undelivered, ends there; an order the Node ran answers before it. Null for every other step.
     */
    private static function drainMs(Operation $operation, OperationEngineStep $step): ?int
    {
        return $step->first_order_expires_ms !== null && self::drainsRetired($operation->kind) && self::retiredCode($operation, $step) !== null
            ? $step->first_order_expires_ms + $step->budget_ms : null;
    }

    /**
     * Stops sending steps: the next transition sees `cancel_requested_at` and ends the run. A bus that is down only delays that
     * transition to the next receipt, deadline or nudge; the cancel itself is recorded already.
     */
    public function cancel(Operation $operation): void
    {
        try {
            $this->bus->nudge($operation->id, 'cancel-'.self::nowMs());
        } catch (Throwable $exception) {
            report($exception);
        }
    }

    /**
     * The reconciler's recovery for a start or an order lost between a commit and its publish: an unfinished Operation with a
     * pending step, or a sent step well past its re-send time, gets one deadline event per minute.
     */
    public function nudgeIfStalled(Operation $operation): void
    {
        if (RustEngineWorker::recovers($operation)) {
            return;
        }

        $engine = ValidatedData::object($operation->state['engine'] ?? null);
        if (RustNodeSshPlan::owns($operation) && isset($engine['finished_ms']) && ! $operation->status->terminal()) {
            $this->finishRustProjection($operation->id);

            return;
        }
        if (RustEngineWorker::owns($operation) && ($engine['start_pending'] ?? null) === true
            && in_array($operation->status, [OperationStatus::Queued, OperationStatus::Running], true)) {
            try {
                $this->bus->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }

            return;
        }
        $now = self::nowMs();
        $stalled = (RustInstanceAdmission::ownsComplete($operation) && ! $operation->status->terminal()
                && is_int($engine['finished_ms'] ?? null) && $now >= ($engine['finish_retry_ms'] ?? 0))
            || OperationEngineStep::query()->where('operation_id', $operation->id)
                ->where(static fn ($query) => $query->where('status', 'pending')
                    ->when(self::requiresReceipt($operation) || RustEngineWorker::owns($operation), static fn ($query) => $query->orWhereIn('status', ['done', 'failed']))
                    ->orWhere(static fn ($sent) => $sent->where('status', 'sent')->where('resend_at_ms', '<', $now - self::NudgeGraceMs)))
                ->exists();
        if (! $stalled) {
            return;
        }
        try {
            $this->bus->nudge($operation->id, 'nudge-'.intdiv($now, 60_000));
        } catch (Throwable $exception) {
            report($exception);
        }
    }

    public static function owns(Operation $operation): bool
    {
        return ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id);
    }

    /**
     * The actions the kind's flow no longer sends, with their codes (`EngineDefinition::RetiredActions`).
     *
     * @return array<string, string|array<string, array<string, string>>>
     */
    private static function retiredActions(string $kind): array
    {
        $flow = EngineKinds::Definitions[$kind] ?? null;

        return $flow === null ? [] : $flow::RetiredActions;
    }

    /** The one successful receipt status of a fenced action, as the flows that send it register it (`FencedSuccess`). */
    private static function fencedSuccess(string $action): ?string
    {
        foreach (EngineKinds::Definitions as $flow) {
            if (isset($flow::FencedSuccess[$action])) {
                return $flow::FencedSuccess[$action];
            }
        }

        return null;
    }

    /** Whether the kind's published retired steps keep their fence until their receipt or drain (`EngineDefinition::DrainsRetired`). */
    private static function drainsRetired(string $kind): bool
    {
        $flow = EngineKinds::Definitions[$kind] ?? null;

        return $flow !== null && $flow::DrainsRetired;
    }

    public static function receiptBound(string $kind): bool
    {
        return (EngineKinds::Definitions[$kind] ?? EngineDefinition::class)::ReceiptBound;
    }

    /**
     * The Operation lock a receipt-bound kind holds until its end: the resource its orders change. A Schedule's enable locks its UUID; a task copy's sync locks its
     * copy, so no removal or other writer of that Instance starts beside it; the group stays fenced by its running Operation.
     */
    public static function fenceKey(Operation $operation): string
    {
        return match ($operation->kind) {
            TaskSyncEngineFlow::Kind => OperationStore::lockKey('instance', ValidatedData::integer(ValidatedData::object($operation->input)['instance_id'] ?? 0)),
            // A Schedule's UUID, so the owner's other Schedules stay free (EngineTargetFence).
            ScheduleEnableEngineFlow::Kind => EngineTargetFence::scheduleKey(ValidatedData::string(ValidatedData::object($operation->input)['id'] ?? null)),
            default => OperationStore::lockKey($operation->target_type, $operation->target_id),
        };
    }

    public static function requiresReceipt(Operation $operation): bool
    {
        if (RustReceiptPlan::nativeMember($operation)) {
            return RustReceiptPlan::nativeMemberPending($operation);
        }
        if (RustNodeSshPlan::owns($operation) || RustWorkerKnownHosts::owns($operation) || RustReceiptPlan::owns($operation) || (in_array($operation->kind, ['database.create', 'database.destroy', 'database.import', 'database_server.create', 'database_server.destroy', 'database_user.create'], true) && RustEngineWorker::owns($operation))) {
            return true;
        }

        return self::owns($operation) && self::receiptBound($operation->kind);
    }

    private static function text(mixed $value): string
    {
        return is_string($value) ? $value : '';
    }

    public static function nowMs(): int
    {
        return (int) Carbon::now()->getTimestampMs();
    }

    /**
     * Applies one receipt to its step. A receipt for a finished step only counts as late.
     *
     * @param  array<string, mixed>  $line
     */
    private static function record(OperationEngineStep $step, array $line, ?Operation $receiptBound = null): void
    {
        if ($receiptBound !== null && ($step->first_order_expires_ms === null || ($line['operation'] ?? null) !== $receiptBound->id.':'.$step->name)) {
            return;
        }
        if (in_array($step->status, ['done', 'failed'], true)) {
            $step->update(['late' => $step->late + 1]);

            return;
        }
        $status = self::text($line['status'] ?? null);
        $reason = self::text($line['reason'] ?? null);
        // A redelivered order's replay carries the first order's result once it exists: that result is the step's.
        if ($status === 'refused' && $reason === 'replayed_nonce' && is_array($line['first'] ?? null)) {
            self::record($step, ValidatedData::object($line['first']), $receiptBound);

            return;
        }
        if ($receiptBound !== null) {
            $success = $step->success ?? self::fencedSuccess($step->action) ?? 'done';
            // An expired order and content the executor could not read never ran: only a terminal result settles the step.
            if (! in_array($status, [$success, 'failed', ...($success === 'done' ? [] : ['done', 'applied', 'output'])], true)
                || ($line['action'] ?? null) !== $step->action || ($line['target'] ?? null) !== $step->target
                || ($line['code'] ?? null) === 'executor.order_expired' || str_starts_with(self::text($line['code'] ?? null), 'blob.')) {
                return;
            }
            if ($status !== 'failed' && ($status !== $success || ($success === 'output' && ! self::evidence($receiptBound, $step, $line)))) {
                $step->update(['status' => 'failed', 'done_ms' => self::nowMs(), 'error_code' => 'engine.receipt_invalid']);

                return;
            }
        }
        match (true) {
            in_array($status, ['done', 'applied', 'output'], true) => $step->update(['status' => 'done', 'done_ms' => self::nowMs(),
                'output' => match ($status) {
                    'applied' => (string) (is_int($line['changes'] ?? null) ? $line['changes'] : 0),
                    'output' => is_string($line['stdout'] ?? null) ? $line['stdout'] : null,
                    default => null,
                }]),
            // The first order's result comes, or came, with its own receipt.
            $status === 'refused' && $reason === 'replayed_nonce' => null,
            // The order waited longer than its expiry: the next transition sends a new one.
            // An order that expired before the executor took its lock never acted either, so it is sent again too.
            $status === 'refused' && $reason === 'expired',
            $status === 'failed' && ($line['code'] ?? null) === 'executor.order_expired' => $step->update(['status' => 'pending']),
            in_array($status, ['failed', 'partial', 'refused'], true) => $step->update(['status' => 'failed', 'done_ms' => self::nowMs(),
                'error_code' => mb_strcut(self::text($line['code'] ?? null) ?: ($reason ?: 'executor.failed'), 0, 128),
                ...($receiptBound !== null && is_string($line['detail'] ?? null) && $line['detail'] !== ''
                    ? ['error_detail' => app(NativeStepFailure::class)->written($step->name, $line['detail'], $receiptBound)['detail']] : [])]),
            default => null,
        };
    }

    /**
     * Whether a fenced step's output is the evidence its kind defines; a kind without a rule takes any text.
     *
     * @param  array<string, mixed>  $line
     */
    private static function evidence(Operation $operation, OperationEngineStep $step, array $line): bool
    {
        $definition = app(EngineKinds::class)->definition($operation->kind);

        return ! $definition instanceof EngineEvidence || $definition->evidence($operation, $step->name, is_string($line['stdout'] ?? null) ? $line['stdout'] : '');
    }

    /**
     * Applies every possible transition of one Operation, then sends its orders, runs its Gateway steps and, at its end, its
     * projection.
     */
    private function advance(int $operationId, bool $deadline = false): void
    {
        $sends = [];
        $locals = [];
        $waits = [];
        $end = null;
        $operation = DB::transaction(function () use ($operationId, $deadline, &$sends, &$locals, &$waits, &$end): ?Operation {
            $operation = Operation::query()->whereKey($operationId)->lockForUpdate()->first();
            if ($operation === null || ! self::owns($operation) || $operation->status->terminal()) {
                return null;
            }
            // The run ended but its projection did not record it: the event came back, so record it again.
            if ((ValidatedData::object($operation->state['engine'] ?? [])['finished_ms'] ?? null) !== null) {
                $end = 'recorded';

                return $operation;
            }
            if ($operation->status === OperationStatus::Queued && isset(FirewallEngineFlow::Binding[$operation->kind])) {
                $this->operations->change($operation, ['status' => OperationStatus::Running, 'started_at' => now()]);
            }
            $now = self::nowMs();
            $steps = self::steps($operationId, lock: true);
            foreach ($steps as $step) {
                self::retire($operation, $step, $now);
            }
            $definition = $this->kinds->definition($operation->kind);
            // A waiting Gateway step's time, from the steps as recorded now: null when it may run at once.
            $until = static fn (OperationEngineStep $step): ?int => $step->node_id === 0 && $definition instanceof EngineWait
                ? $definition->waitUntilMs($operation, $step->name, new EngineRun($operationId, $steps, 0, null)) : null;
            $done = static fn (string $dep): bool => ($steps[$dep] ?? null)?->status === 'done';
            // A step may wait for an optional step: it runs once that step ended either way, as the Operation does not fail by it.
            $row = static fn (string $dep): ?OperationEngineStep => array_key_exists($dep, $steps) ? $steps[$dep] : null;
            $met = static fn (string $dep): bool => $done($dep) || ($row($dep)?->optional === true && $row($dep)->status === 'failed');
            // A failure step waits for the failure steps it names while they run, and is skipped once any step it names cannot be done.
            $blocked = static fn (string $dep): bool => ! $done($dep) && ! ($row($dep)?->on_failure === true && in_array($row($dep)->status, ['pending', 'sent'], true));
            $receiptBound = self::requiresReceipt($operation);
            $cancel = $operation->cancel_requested_at !== null;
            // A receipt-bound cancel or failure sends no new step: it waits for each published order's terminal receipt, then runs
            // the failure steps for the work that was done, and ends. A step whose first order was never published did nothing.
            $published = static fn (OperationEngineStep $step): bool => $step->first_order_expires_ms !== null;
            $outstanding = array_any($steps, static fn (OperationEngineStep $step): bool => $step->status === 'sent' && $published($step));
            $acted = array_any($steps, $published);
            foreach ($steps as $step) {
                if (! $receiptBound && $step->status === 'sent' && $step->first_sent_ms !== null && $now - $step->first_sent_ms > $step->budget_ms) {
                    $step->update(['status' => 'failed', 'done_ms' => $now, 'error_code' => 'engine.step_budget_exceeded']);
                }
            }
            $main = array_filter($steps, static fn (OperationEngineStep $step): bool => ! $step->on_failure && ! $step->optional);
            $failed = array_any($main, static fn (OperationEngineStep $step): bool => $step->status === 'failed');
            $pending = array_any($main, static fn (OperationEngineStep $step): bool => $step->status === 'sent' && $published($step));
            $rescue = $receiptBound ? ($failed || ($cancel && $acted)) && ! $pending : $failed;
            foreach ($steps as $step) {
                if ($receiptBound && ($cancel || $failed) && ! $step->on_failure) {
                    if ($step->status !== 'sent' || ! $published($step)) {
                        continue; // Only a published order is resent until its terminal receipt.
                    }
                } elseif ($step->on_failure !== $rescue && ! ($receiptBound && ! $step->on_failure && $step->status === 'sent' && $published($step))) {
                    // A failed receipt-bound run still resends each published order until its terminal receipt.
                    continue; // A failed run sends no more of its own steps; a run without a failure none of its failure steps.
                }
                if ($step->on_failure && $step->status === 'pending' && array_any($step->after, $blocked)) {
                    $step->update(['status' => 'skipped', 'done_ms' => $now]);

                    continue;
                }
                $ready = $step->status === 'pending' && array_all($step->after, $met);
                // A receipt-bound run's Gateway step whose worker was lost after it was marked sent runs again: each is idempotent.
                $overdue = $deadline && $step->status === 'sent' && $now >= ($step->resend_at_ms ?? PHP_INT_MAX)
                    && ($step->node_id > 0 || $receiptBound || $until($step) !== null);
                if (! $ready && ! $overdue) {
                    continue;
                }
                // A Node step that earlier results made unneeded is done without an order (EngineSkip).
                if ($ready && $step->node_id > 0 && $definition instanceof EngineSkip
                    && ! $definition->needed($operation, $step->name, new EngineRun($operationId, $steps, 0, null))) {
                    $step->update(['status' => 'done', 'done_ms' => $now, 'output' => 'not needed']);

                    continue;
                }
                // A removal's retired step the old path published is never resent: its deadline waits for its receipt until its drain.
                $drain = self::drainMs($operation, $step);
                if ($drain !== null) {
                    $step->update(['resend_at_ms' => $drain]);
                    $waits[$step->name] = [$step->sends, $drain];

                    continue;
                }
                // A wait keeps its time on the step and its deadline on the bus: nothing holds a process, so a restart resumes
                // what is left, and a cancel ends the run before the step runs.
                $wait = $until($step);
                if ($wait !== null && $wait > $now) {
                    $step->update(['status' => 'sent', 'sends' => $step->sends + 1, 'first_sent_ms' => $step->first_sent_ms ?? $now, 'resend_at_ms' => $wait]);
                    $waits[$step->name] = [$step->sends, $wait];

                    continue;
                }
                if ($receiptBound && ! self::withinReplayWindow($step, $now + ExecutorOrderSigner::StepExpiresAfterMs)) {
                    $step->update(['resend_at_ms' => null]);

                    continue;
                }
                $step->update(['status' => 'sent', 'sends' => $step->sends + 1, 'first_sent_ms' => $step->first_sent_ms ?? $now,
                    'resend_at_ms' => $now + $step->resend_ms]);
                $step->node_id === 0 ? $locals[] = $step->name : $sends[$step->name] = $step->sends;
            }
            $rescued = array_all(array_filter($steps, static fn (OperationEngineStep $step): bool => $step->on_failure),
                static fn (OperationEngineStep $step): bool => in_array($step->status, ['done', 'failed', 'skipped'], true));
            // What happened on the Nodes comes first: a cancel that came after every step ended does not hide its result. A failed run
            // ends once its failure steps ended.
            $end = match (true) {
                // A receipt-bound run that failed keeps its fence until each published order has its terminal receipt.
                $failed => $rescued && ! ($receiptBound && $outstanding) ? 'failed' : null,
                array_all($main, static fn (OperationEngineStep $step): bool => $step->status === 'done') => 'succeeded',
                $receiptBound && $cancel => ! $outstanding && (! $acted || $rescued) ? 'cancelled' : null,
                $cancel => 'cancelled',
                default => null,
            };
            $state = $operation->state ?? [];
            if ($end !== null) {
                $state['engine'] = [...ValidatedData::object($state['engine'] ?? []), 'finished_ms' => $now];
                $sends = $locals = $waits = [];
            }
            $state['native_progress'] = self::progress($operationId, $steps);
            // A started wait is the current step until it ends; an early event keeps it.
            $this->operations->change($operation, ['state' => $state, 'current_step' => $end === null ? (array_key_last($sends) ?? (end($locals) ?: (array_key_last($waits) ?? $operation->current_step))) : null]);

            return $operation;
        });
        if ($operation === null) {
            return;
        }
        $definition = $this->kinds->definition($operation->kind);
        foreach ($waits as $name => [$attempt, $atMs]) {
            try {
                $this->bus->scheduleDeadline($operationId, $name, $attempt, $atMs);
            } catch (Throwable $exception) {
                // The step keeps its time: the reconciler's nudge runs it once that time has passed.
                report($exception);
            }
        }
        if ($this->send($operation, $definition, $sends)) {
            $this->advance($operationId);

            return;
        }
        foreach ($locals as $name) {
            $this->runLocal($operation, $definition, $name);
        }
        if ($end !== null) {
            $this->finish($operation, $definition);
        }
    }

    /** A committed finish can be projected even while the Rust worker is offline. */
    private function finishRustProjection(int $id): bool
    {
        $operation = Operation::query()->whereKey($id)->where('state->engine->owner', 'rust')
            ->whereNotNull('state->engine->finished_ms')->first();
        if ($operation === null) {
            return false;
        }
        if (RustNodeSshPlan::owns($operation)) {
            app(RustNodeSshPlan::class)->settle($id);

            return true;
        }
        $receiptProjection = self::requiresReceipt($operation) && (RustHostControl::owns($operation)
            || RustInstanceDestroy::owns($operation)
            || ($operation->kind === TaskSyncEngineFlow::Kind && data_get($operation->state, 'engine.plan') === TaskSyncEngineFlow::RustPlan));
        if (! $receiptProjection && ! RustInstanceAdmission::ownsComplete($operation) && ! RustInstanceFleet::projects($operation)) {
            return false;
        }
        if (! $operation->status->terminal()) {
            $this->finish($operation, $this->kinds->definition($operation->kind));
        }

        return true;
    }

    /**
     * Runs the kind's projection of the ended run. A projection that throws is tried again after a growing backoff, by a
     * deadline rather than the message's redelivery, and after FinishAttempts the Operation fails with
     * `engine.projection_failed`: its lock goes, nothing is redelivered and nothing more is logged.
     */
    private function finish(Operation $operation, EngineDefinition $definition): void
    {
        $engine = ValidatedData::object($operation->refresh()->state['engine'] ?? []);
        $attempts = ValidatedData::integer($engine['finish_attempts'] ?? 0);
        if (self::nowMs() < ValidatedData::integer($engine['finish_retry_ms'] ?? 0)) {
            return; // A backed-off retry waits for its own deadline.
        }
        try {
            // No transaction here: a projection reads the network (a Node, the vault, the bus) before it takes the writer, and
            // commits its terminal result with the writes that depend on it in its own transaction.
            if (RustInstanceAdmission::ownsComplete($operation)) {
                app(RustInstanceSettlement::class)->apply($operation->id, $operation->kind);
            } else {
                $definition->finish($operation, $this->run($operation->id));
            }

            return;
        } catch (Throwable $exception) {
            report($exception);
        }
        $attempts++;
        $state = $operation->refresh()->state ?? [];
        if ($attempts >= self::FinishAttempts) {
            $state['engine'] = [...ValidatedData::object($state['engine'] ?? []), 'finish_attempts' => $attempts, 'finish_retry_ms' => null];
            $this->failExhausted($operation, $state);

            return;
        }
        $at = self::nowMs() + self::FinishBackoffMs * 2 ** ($attempts - 1);
        $state['engine'] = [...ValidatedData::object($state['engine'] ?? []), 'finish_attempts' => $attempts, 'finish_retry_ms' => $at];
        $this->operations->change($operation, ['state' => $state], onlyWhileOpen: true);
        try {
            $this->bus->scheduleDeadline($operation->id, self::ProjectionStep, $attempts, $at);
        } catch (Throwable $exception) {
            // Without its deadline the retry runs at the message's redelivery instead; the attempt still counts.
            $state['engine']['finish_retry_ms'] = null;
            $this->operations->change($operation, ['state' => $state], onlyWhileOpen: true);

            throw $exception;
        }
    }

    /**
     * Ends an Operation whose projection kept throwing. The usual terminal write runs the kind's lifecycle hooks, which may be
     * what threw: when it fails too, the end is written without them, so the Operation still fails, its lock goes and the next
     * delivery finds it ended and is acknowledged.
     *
     * @param  array<string, mixed>  $state
     */
    private function failExhausted(Operation $operation, array $state): void
    {
        $changes = ['status' => OperationStatus::Failed, 'error_code' => self::ProjectionFailed, 'failed_step' => self::ProjectionStep,
            'current_step' => null, 'finished_at' => now(), 'lock_key' => null, 'state' => $state,
            'result' => ['error_code' => self::ProjectionFailed, 'failed_step' => self::ProjectionStep]];
        try {
            $this->operations->change($operation, $changes, onlyWhileOpen: true);

            return;
        } catch (Throwable $exception) {
            report($exception);
        }
        DB::transaction(static function () use ($operation, $changes): void {
            $current = Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail();
            if (! $current->status->terminal()) {
                $current->forceFill([...$changes, 'sequence' => $current->sequence + 1])->save();
            }
        });
        if (RoutePublicationHolds::tracks($operation->kind)) {
            app(RoutePublicationHolds::class)->release($operation->id, false);
        }
        try {
            app(OperationBroadcaster::class)->changed($operation->refresh(), true);
        } catch (Throwable $exception) {
            report($exception); // Watchers read the end at their next poll.
        }
    }

    /**
     * Schedules each step's deadline, then publishes its order. A step whose order cannot be made, such as an input the kind
     * cannot build or an order over 4 KB, normally fails at once. Other send failures return that step to pending and throw,
     * so JetStream delivers the event again. A receipt-bound send instead keeps its reserved deadline and lets it or the
     * reconciler drive the next transition. Sending the deadline first covers a crash before order publication.
     *
     * @param  array<string, int>  $attempts
     * @return bool Whether a step failed, so the Operation must advance to its end.
     */
    private function send(Operation $operation, EngineDefinition $definition, array $attempts): bool
    {
        if ($attempts === []) {
            return false;
        }
        $run = $this->run($operation->id);
        if (self::requiresReceipt($operation)) {
            $failed = false;
            foreach ($attempts as $name => $attempt) {
                $step = $run->steps[$name];
                if ($step->status === 'sent' && $step->sends === $attempt) {
                    $failed = $this->sendFencedOrder($operation, $definition, $step, $run) || $failed;
                }
            }

            return $failed;
        }
        $signer = ExecutorOrderSigner::fromConfig();
        $invalid = [];
        $unsent = [];
        $refused = [];
        foreach (array_keys($attempts) as $name) {
            $step = $run->steps[$name];
            try {
                $input = $definition->input($operation, $name, $run);
            } catch (EngineStepRefusal $refusal) {
                // A flow that refuses to send a step by design, such as past its own deadline, fails it with its code.
                $refused[$name] = $refusal;

                continue;
            } catch (Throwable $exception) {
                report($exception);
                $invalid[] = $name;

                continue;
            }
            try {
                // Content goes to the Node's own content keys first; the signed order names only its SHA-256.
                $input = EngineContent::upload($this->bus, $step->node_id, $input);
            } catch (Throwable $exception) {
                report($exception);
                $unsent[] = $name;

                continue;
            }
            try {
                $order = $signer->signStep($operation, $step->node_id, $name, $step->action, $step->target, $input);
            } catch (Throwable $exception) {
                report($exception);
                $invalid[] = $name;

                continue;
            }
            try {
                $this->bus->scheduleDeadline($operation->id, $name, $step->sends, (int) $step->resend_at_ms);
                $this->bus->publishOrder($step->node_id, $order);
            } catch (Throwable $exception) {
                report($exception);
                $unsent[] = $name;
            }
        }
        $failed = $invalid !== [] && OperationEngineStep::query()->where('operation_id', $operation->id)->whereIn('name', $invalid)->where('status', 'sent')
            ->update(['status' => 'failed', 'done_ms' => self::nowMs(), 'error_code' => 'engine.order_invalid']) > 0;
        foreach ($refused as $name => $refusal) {
            $failed = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $name)->where('status', 'sent')
                ->update(['status' => 'failed', 'done_ms' => self::nowMs(), 'error_code' => mb_strcut($refusal->errorCode, 0, 128),
                    'error_detail' => mb_strcut($refusal->detail, 0, 4096)]) > 0 || $failed;
        }
        if ($unsent !== []) {
            OperationEngineStep::query()->where('operation_id', $operation->id)->whereIn('name', $unsent)->where('status', 'sent')
                ->update(['status' => 'pending']);
            throw new RuntimeException('engine.publish_failed: '.implode(',', $unsent));
        }

        return $failed;
    }

    /** @return bool Whether the step failed for good: its order cannot be built or signed, and none was ever published. */
    private function sendFencedOrder(Operation $operation, EngineDefinition $definition, OperationEngineStep $step, EngineRun $run): bool
    {
        try {
            $input = $definition->input($operation, $step->name, $run);
        } catch (Throwable $exception) {
            report($exception);

            return $this->failUnpublished($step);
        }
        try {
            $input = EngineContent::upload($this->bus, $step->node_id, $input);
        } catch (Throwable $exception) {
            Log::warning('Could not send the fenced order.', ['operation_id' => $operation->id, 'exception_type' => $exception::class]);

            return false;
        }
        try {
            // A signer the Gateway cannot load yet is its configuration, which a later send may find; an order the signer
            // refuses, such as one over 4 KB, is refused again on every send.
            $order = ExecutorOrderSigner::fromConfig()->signStep($operation, $step->node_id, $step->name, $step->action, $step->target, $input);
        } catch (InvalidArgumentException $exception) {
            report($exception);

            return $this->failUnpublished($step);
        } catch (Throwable $exception) {
            Log::warning('Could not send the fenced order.', ['operation_id' => $operation->id, 'exception_type' => $exception::class]);

            return false;
        }
        try {
            $this->bus->scheduleDeadline($operation->id, $step->name, $step->sends, (int) $step->resend_at_ms);
            $this->bus->publishOrder($step->node_id, $order, fn (): bool => $this->claimPublication($step, $order->expiresMs));
        } catch (Throwable $exception) {
            Log::warning('Could not send the fenced order.', ['operation_id' => $operation->id, 'exception_type' => $exception::class]);
        }

        return false;
    }

    /** A step that no order of ever reached a Node fails as an invalid order; one that was published waits for its receipt. */
    private function failUnpublished(OperationEngineStep $attempt): bool
    {
        return DB::transaction(static fn (): bool => OperationEngineStep::query()->whereKey($attempt->id)->where('status', 'sent')
            ->where('sends', $attempt->sends)->whereNull('first_order_expires_ms')
            ->update(['status' => 'failed', 'done_ms' => self::nowMs(), 'error_code' => 'engine.order_invalid']) > 0);
    }

    /** Commits the earliest possible publication under the same lock as cancellation and receipts. */
    private function claimPublication(OperationEngineStep $attempt, int $expiryMs): bool
    {
        return DB::transaction(function () use ($attempt, $expiryMs): bool {
            $operation = Operation::query()->lockForUpdate()->findOrFail($attempt->operation_id);
            $step = OperationEngineStep::query()->lockForUpdate()->findOrFail($attempt->id);
            if (! self::requiresReceipt($operation) || $operation->status->terminal()
                || (ValidatedData::object($operation->state['engine'] ?? [])['finished_ms'] ?? null) !== null
                || $operation->lock_key !== self::fenceKey($operation)
                || $step->status !== 'sent' || $step->sends !== $attempt->sends || $step->resend_at_ms === null || self::nowMs() >= $expiryMs
                || ($step->first_order_expires_ms === null && $operation->cancel_requested_at !== null && ! $step->on_failure)
                || ! self::withinReplayWindow($step, $expiryMs)) {
                return false;
            }
            if ($step->first_order_expires_ms === null) {
                $step->update(['first_order_expires_ms' => $expiryMs]);
            }

            return true;
        });
    }

    /** The earliest Node acceptance is the first expiry minus its allowed lookahead. A repeat must expire before that result can be pruned. */
    private static function withinReplayWindow(OperationEngineStep $step, int $expiryMs): bool
    {
        return $step->first_order_expires_ms === null
            || $expiryMs <= $step->first_order_expires_ms - ExecutorOrderSigner::MaxExpiryAheadMs + ExecutorJournalLookup::RetentionMs;
    }

    /** Runs one Gateway step outside any transaction, records its result like a receipt, and advances. */
    private function runLocal(Operation $operation, EngineDefinition $definition, string $name): void
    {
        try {
            $line = ['status' => 'output', 'stdout' => $definition->local($operation, $name, $this->run($operation->id))];
        } catch (EngineStepRefusal $refusal) {
            $line = ['status' => 'failed', 'code' => $refusal->errorCode, 'detail' => mb_strcut($refusal->detail, 0, 4096)];
        } catch (Throwable $exception) {
            report($exception);
            $line = ['status' => 'failed', 'code' => 'engine.'.$name.'_failed'];
        }
        DB::transaction(static function () use ($operation, $name, $line): void {
            $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $name)->lockForUpdate()->firstOrFail();
            self::record($step, $line);
            if (is_string($line['detail'] ?? null)) {
                $step->update(['error_detail' => $line['detail']]);
            }
        });
        $this->advance($operation->id);
    }

    private function run(int $operationId): EngineRun
    {
        $operation = Operation::query()->findOrFail($operationId);
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $started = $engine['started_ms'] ?? null;
        $finished = $engine['finished_ms'] ?? null;

        return new EngineRun($operationId, self::steps($operationId), is_int($started) ? $started : self::nowMs(), is_int($finished) ? $finished : null);
    }

    /** @return array<string, OperationEngineStep> */
    private static function steps(int $operationId, bool $lock = false): array
    {
        $query = OperationEngineStep::query()->where('operation_id', $operationId)->orderBy('id');
        $steps = [];
        foreach (($lock ? $query->lockForUpdate() : $query)->get() as $step) {
            $steps[$step->name] = $step;
        }

        return $steps;
    }

    /**
     * The steps in the shape a Swamp run's progress has, so `operation:show`, the CLI, MCP and Conn read them unchanged.
     *
     * @param  array<string, OperationEngineStep>  $steps
     * @return array<string, mixed>
     */
    private static function progress(int $operationId, array $steps): array
    {
        $at = static fn (?int $ms): ?string => $ms === null ? null : Carbon::createFromTimestampMs($ms)->toIso8601ZuluString('millisecond');
        $rows = [];
        $active = [];
        foreach ($steps as $step) {
            if ($step->first_sent_ms === null) {
                continue;
            }
            $status = match ($step->status) {
                'done' => 'succeeded', 'failed' => 'failed', default => 'running'
            };
            $rows[$step->name] = ['name' => $step->name, 'job' => 'engine', 'status' => $status,
                'started_at' => $at($step->first_sent_ms), 'finished_at' => $status === 'running' ? null : $at($step->done_ms)];
            if ($status === 'running') {
                $active[$step->name] = ['step' => $step->name, 'started_at' => $at($step->first_sent_ms)];
            }
        }

        return ['run' => EngineRun::runIdOf($operationId), 'seq' => array_sum(array_map(static fn (OperationEngineStep $step): int => $step->sends, $steps)),
            'active' => $active, 'steps' => $rows];
    }
}
