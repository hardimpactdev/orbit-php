<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Domain\Engine\RustLocalOperation;
use App\Domain\InstanceMigration\DeferredMigrationScheduleRuns;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Schedules\ScheduleFires;
use App\Domain\Tasks\TaskCheckBase;
use App\Domain\Tasks\TaskEnd;
use App\Models\Operation;
use Carbon\CarbonImmutable;
use Closure;

/** Explicit execution budgets, measured history and a separate admission deadline. */
final class OperationRunBudgets
{
    private const int UnmeasuredSeconds = 1800;

    /**
     * Stop-gap floor for a budget derived from history: one quick first success must not cancel a later, larger run (instance.migrate
     * 16674 at 120 s after a 56 s first success). Removed when every kind's budget comes from its workflow's declared step timeouts.
     */
    private const int LearnedFloorSeconds = 900;

    private const int AdmissionSeconds = 600;

    /**
     * Kinds whose admission captures `input.run_budget_seconds` and hands it to their SSH steps as the step time limit. The
     * captured number wins over the kind's history, so the Gateway deadline and the step limits agree.
     *
     * @var list<string>
     */
    private const array CapturedKinds = [OperationKinds::TasksCheck];

    /** @var array<string,int>|null One observer pass, never a cross-request cache. */
    private static ?array $history = null;

    public static function duringTick(Closure $tick): void
    {
        $previous = self::$history;
        self::$history = [];
        try {
            $tick();
        } finally {
            self::$history = $previous;
        }
    }

    public static function seconds(Operation $operation): int
    {
        if (($binding = RustLocalOperation::binding($operation)) !== null) {
            return $binding['budget_seconds'];
        }
        if (RustInstanceAdmission::completeUnclaimed($operation) || (! isset($operation->state['swamp_run_id']) && $operation->attempts === 0)) {
            return self::AdmissionSeconds;
        }
        $captured = $operation->input['run_budget_seconds'] ?? null;
        if (in_array($operation->kind, self::CapturedKinds, true) && is_int($captured) && $captured > 0) {
            return $captured;
        }
        $budget = OperationBudgetTable::SecondsByKind[$operation->kind] ?? null;
        if (is_int($budget)) {
            return $budget;
        }
        if (is_string($budget)) {
            $seconds = $operation->input[$budget] ?? null;
            if (is_int($seconds) && $seconds > 0) {
                return $seconds;
            }
            if ($operation->kind === 'schedule.run') {
                $timeout = $operation->input['timeout_seconds'] ?? null;
                if (is_int($timeout) && $timeout > 0) {
                    return $timeout + ScheduleFires::MarginSeconds;
                }
            }

            return OperationBudgetTable::UncapturedSeconds[$operation->kind] ?? 60;
        }

        return self::historySeconds($operation->kind);
    }

    /** The longest successful run of the kind in the last 14 days x 1.5, rounded up to a minute, at least 15 minutes; 30 minutes without a success. */
    public static function historySeconds(string $kind): int
    {
        if (isset(self::$history[$kind])) {
            return self::$history[$kind];
        }
        $longest = null;
        $localKind = in_array($kind, RustLocalOperation::MetricsKinds, true);
        foreach (Operation::query()->where('kind', $kind)->where('status', OperationStatus::Succeeded)
            ->whereNotNull('started_at')->where('finished_at', '>=', now()->subDays(14))->where('finished_at', '<=', now())
            ->whereNotNull('state->swamp_run_id')->select($localKind
                ? ['id', 'kind', 'operation_version', 'parent_operation_id', 'target_type', 'target_id', 'node_id', 'input', 'state', 'started_at', 'finished_at']
                : ['started_at', 'finished_at'])->cursor() as $success) {
            if (($localKind && RustLocalOperation::owns($success)) || $success->started_at === null || $success->finished_at === null) {
                continue;
            }
            $duration = $success->started_at->diffInSeconds($success->finished_at, false);
            if ($duration >= 0) {
                $longest = max($longest ?? 0, $duration);
            }
        }
        $seconds = $longest === null ? self::UnmeasuredSeconds : max(self::LearnedFloorSeconds, (int) ceil($longest * 1.5 / 60) * 60);
        if (self::$history !== null) {
            self::$history[$kind] = $seconds;
        }

        return $seconds;
    }

    /** Held writes, Schedule fires and proof children start their clocks when released. */
    public static function deadline(Operation $operation): ?CarbonImmutable
    {
        if (($binding = RustLocalOperation::binding($operation)) !== null) {
            return CarbonImmutable::createFromTimestampMs($binding['deadline_ms']);
        }
        if (RoutePublicationHolds::waitsForNodes($operation) || DeferredMigrationScheduleRuns::waiting($operation) || TaskEnd::waitsForDestroy($operation) || TaskCheckBase::waits($operation)) {
            return null;
        }
        $start = $operation->started_at ?? $operation->created_at;

        return $start === null ? null : CarbonImmutable::instance($start)->addSeconds(self::seconds($operation));
    }
}
