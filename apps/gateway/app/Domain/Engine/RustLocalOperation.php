<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Tasks\TaskRustForge;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use LogicException;
use Throwable;

/** A Rust-owned Operation whose admitted plan has no engine steps. */
final readonly class RustLocalOperation
{
    public const string MetricsExporter = 'metrics.exporter_preference';

    public const string MetricsCredentialReset = 'metrics.credentials_reset';

    public const array VaultKinds = ['vault.setup', 'vault.sync', 'vault.teardown'];

    public const array MetricsKinds = ['metrics.exporter_enable', 'metrics.exporter_disable'];

    private const int NudgeGraceMs = 30_000;

    public function __construct(private MachineBus $bus, private OperationStore $store) {}

    /**
     * @param  array<string, mixed>  $input
     * @param  array<string, mixed>  $plan
     */
    public function admit(string $kind, string $targetType, int $targetId, int $nodeId, array $input, ?string $requestId, string $name, array $plan, ?string $lockKey = null, string $trigger = 'operator'): Operation
    {
        if (DB::transactionLevel() === 0) {
            throw new LogicException('A local Operation requires an admission transaction.');
        }
        app(DirectOperation::class)->writer($kind);
        $operation = $this->store->create($kind, $targetType, $targetId, $nodeId, $input, $trigger, $requestId, lockKey: $lockKey, prepareNativeStart: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        $deadline = OperationRunBudgets::deadline($operation);
        if ($deadline === null) {
            throw new LogicException('A local Operation requires an admission deadline.');
        }
        $operation->forceFill(['state' => [...($operation->state ?? []), 'engine' => [
            ...$plan, 'owner' => 'rust', 'local_plan' => $name, 'deadline_ms' => (int) $deadline->getTimestampMs(),
            'budget_seconds' => OperationRunBudgets::seconds($operation), 'start_pending' => true,
        ], 'swamp_run_id' => EngineRun::runIdOf($operation->id)]]);
        if (! self::owns($operation)) {
            throw new LogicException('The local Operation does not match its admitted plan.');
        }
        $operation->save();
        $id = $operation->id;
        DB::afterCommit(fn () => $this->publish($id));

        return $operation;
    }

    public static function owns(Operation $operation): bool
    {
        return self::binding($operation) !== null;
    }

    /**
     * Whether the local plan sends executor orders, so its receipts belong to the Rust worker. The credential reset runs one
     * `rotate` step on the Metrics Node's executor; every other local plan has no engine steps, and a receipt for it has no reader.
     */
    public static function receivesReceipts(Operation $operation): bool
    {
        return $operation->kind === self::MetricsCredentialReset && self::owns($operation);
    }

    /** @return array{deadline_ms: int, budget_seconds: int, start_pending: bool}|null */
    public static function binding(Operation $operation): ?array
    {
        $engine = $operation->state['engine'] ?? null;
        if (! is_array($engine) || ($engine['owner'] ?? null) !== 'rust' || ! Engine::owns($operation)
            || ! is_int($engine['deadline_ms'] ?? null) || $engine['deadline_ms'] <= 0
            || ! is_int($engine['budget_seconds'] ?? null) || $engine['budget_seconds'] <= 0
            || ! is_bool($engine['start_pending'] ?? null)) {
            return null;
        }

        $valid = match ($engine['local_plan'] ?? null) {
            self::MetricsExporter => self::ownsMetricsExporter($operation, $engine['observed_preference'] ?? null),
            self::MetricsCredentialReset => self::ownsMetricsCredentialReset($operation),
            'tasks.pr_ready.r1', 'tasks.pr_merge.r1', 'tasks.dependency_merge.r1' => TaskRustForge::binds($operation, $engine),
            'vault.setup.r1', 'vault.sync.r1', 'vault.teardown.r1' => self::ownsVault($operation, $engine),
            default => false,
        };

        return $valid ? ['deadline_ms' => $engine['deadline_ms'], 'budget_seconds' => $engine['budget_seconds'], 'start_pending' => $engine['start_pending']] : null;
    }

    /** @param array<string,mixed> $engine */
    private static function ownsVault(Operation $operation, array $engine): bool
    {
        $fence = OperationStore::lockKey('vault', $operation->target_id);
        $receiptPlan = $engine['receipt_plan'] ?? null;

        return in_array($operation->kind, self::VaultKinds, true) && $operation->operation_version === 1
            && $operation->parent_operation_id === null && $operation->target_type === 'vault'
            && $operation->node_id === $operation->target_id && $engine['local_plan'] === $operation->kind.'.r1'
            && ($operation->status->terminal() || $operation->lock_key === $fence)
            && is_array($receiptPlan) && ($receiptPlan['kind'] ?? null) === $operation->kind
            && ($receiptPlan['fence'] ?? null) === $fence;
    }

    /** The Rust worker runs the reset as one executor step on the Metrics Node; no Gateway source address is bound. */
    private static function ownsMetricsCredentialReset(Operation $operation): bool
    {
        $target = $operation->input['address'] ?? null;
        $fingerprint = $operation->input['pending_fingerprint'] ?? null;

        return $operation->kind === self::MetricsCredentialReset
            && $operation->operation_version === 1 && $operation->parent_operation_id === null
            && $operation->target_type === 'metrics' && $operation->node_id !== null && $operation->target_id === $operation->node_id
            && ($operation->status->terminal() || $operation->lock_key === MetricsMutationFence::LockKey)
            && is_string($target) && filter_var($target, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false
            && is_string($fingerprint) && preg_match('/\A[a-f0-9]{64}\z/', $fingerprint) === 1;
    }

    private static function ownsMetricsExporter(Operation $operation, mixed $observed): bool
    {
        $enabled = $operation->kind === 'metrics.exporter_enable';
        $input = $operation->input;

        return in_array($operation->kind, self::MetricsKinds, true)
            && $operation->operation_version === 1 && $operation->parent_operation_id === null
            && $operation->target_type === 'metrics' && $operation->node_id !== null && $operation->target_id === $operation->node_id
            && ($input['exporter_node_id'] ?? null) === $operation->node_id && ($input['enabled'] ?? null) === $enabled
            && array_key_exists('metrics_address', $input) && $input['metrics_address'] === null
            && array_key_exists('runtime', $input) && $input['runtime'] === null
            && array_key_exists('service', $input) && $input['service'] === null
            && $observed === ($enabled ? 'enabled' : 'disabled');
    }

    public function recover(Operation $operation): void
    {
        $binding = self::binding($operation);
        if ($operation->status->terminal() || $binding === null || ! $binding['start_pending']) {
            return;
        }
        $now = Engine::nowMs();
        if ($operation->cancel_requested_at !== null || $now >= $binding['deadline_ms']) {
            try {
                $this->bus->nudge($operation->id, 'nudge-'.intdiv($now, 60_000));
            } catch (Throwable $exception) {
                report($exception);
            }
        } elseif ($operation->created_at !== null && $now - $operation->created_at->getTimestampMs() >= self::NudgeGraceMs) {
            $this->publish($operation->id);
        }
    }

    private function publish(int $operation): void
    {
        try {
            $this->bus->publishStart($operation);
        } catch (Throwable $exception) {
            report($exception);
        }
    }
}
