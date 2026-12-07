<?php

declare(strict_types=1);

namespace App\Data\Operations;

use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use DateTimeInterface;
use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;
use Spatie\LaravelData\Optional;

/** The public Operation record. Reads and cancellation use a compact input and observed native steps. */
#[MapOutputName(SnakeCaseMapper::class)]
final class OperationData extends Data
{
    /** @param list<OperationStepData>|Optional $steps */
    public function __construct(
        public int $id,
        public string $kind,
        public string $targetType,
        public int $targetId,
        /** @var array<string, mixed>|list<never> */
        public array $input,
        public string $status,
        public int $sequence,
        public ?string $currentStep,
        public ?string $failedStep,
        public ?string $errorCode,
        /** @var array<string, mixed>|null */
        public ?array $result,
        public bool $cancelRequested,
        public int $attempts,
        public ?string $triggeredBy,
        public ?int $callerNodeId,
        public ?string $callerNodeName,
        public ?string $createdAt,
        public ?string $startedAt,
        public ?string $finishedAt,
        public ?int $pollAfterSeconds,
        /** @var array{error_code:string}|null */
        public ?array $assistance = null,
        /** @var array{code:?string,detail:string,stderr_recorded?:bool}|null */
        public ?array $error = null,
        public ?string $currentStepStartedAt = null,
        public ?string $currentStepObservedAt = null,
        public array|Optional $steps = new Optional,
        public ?string $overdueSince = null,
        public ?string $holdWaitReason = null,
        public ?string $readyAt = null,
    ) {}

    /** Public reads retain domain results without returning the execution plan. */
    public static function summary(Operation $operation, ?string $callerNodeName = null): self
    {
        $data = self::fromModel($operation, $callerNodeName);
        $data->input = self::scalars($data->input);
        $data->steps = self::recordedSteps($operation);

        return $data;
    }

    /**
     * @param  array<array-key, mixed>  $input
     * @return array<array-key, mixed>
     */
    private static function scalars(array $input): array
    {
        return array_filter($input, static fn (mixed $value): bool => $value === null || is_bool($value) || is_int($value) || is_float($value)
            || (is_string($value) && strlen($value) <= 512));
    }

    /** docs/reference/operations.md#follow-an-operation-by-polling: null once terminal, else 2 growing to 15. */
    private static function pollAfterSeconds(Operation $operation): ?int
    {
        return match (true) {
            $operation->status->terminal() => null,
            $operation->started_at === null => 2,
            default => min(15, 2 + intdiv(max(0, (int) $operation->started_at->diffInSeconds(now()) - 10), 10)),
        };
    }

    /** @return list<OperationStepData> */
    private static function recordedSteps(Operation $operation): array
    {
        $progress = $operation->state['native_progress'] ?? [];
        $rows = is_array($progress) && is_array($progress['steps'] ?? null) ? $progress['steps'] : [];
        $steps = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_string($row['name'] ?? null) || ! is_string($row['job'] ?? null) || ! is_string($row['status'] ?? null)) {
                continue;
            }
            $steps[] = new OperationStepData($row['name'], $row['job'], $row['status'],
                is_string($row['started_at'] ?? null) ? $row['started_at'] : null,
                is_string($row['finished_at'] ?? null) ? $row['finished_at'] : null);
        }

        return $steps;
    }

    private static function progressTime(Operation $operation, string $field): ?string
    {
        $progress = $operation->state['native_progress'] ?? null;
        $active = is_array($progress) && is_array($progress['active'] ?? null) ? $progress['active'] : [];
        $current = $active === [] ? null : end($active);

        return $operation->current_step !== null && is_array($current) && is_string($current[$field] ?? null) ? $current[$field] : null;
    }

    /** Why a Route write or a removal waits in the Gateway (RoutePublicationHolds), while it waits; null otherwise. */
    private static function holdWaitReason(Operation $operation): ?string
    {
        $reason = $operation->state['hold_wait_reason'] ?? null;

        return $operation->status === OperationStatus::Waiting && isset($operation->state['hold_nodes']) && is_string($reason) ? $reason : null;
    }

    public static function fromModel(Operation $operation, ?string $callerNodeName = null): self
    {
        $failure = $operation->state['native_failure'] ?? null;
        $input = $operation->input;
        if ($operation->kind === 'instance.clone' && is_array($input['rust_clone'] ?? null)) {
            unset($input['rust_clone']['members'], $input['rust_clone']['member_reload_nonce']);
        }
        if (in_array($operation->kind, ['process.create', 'process.update'], true)) {
            if (($input['keyed_runtime_digest'] ?? false) !== true) {
                unset($input['spec'], $input['content_hash']);
            }
            unset($input['keyed_runtime_digest']);
        }

        return new self(
            id: $operation->id,
            kind: $operation->kind,
            targetType: $operation->target_type,
            targetId: $operation->target_id,
            input: $input,
            status: $operation->status->value,
            sequence: $operation->sequence,
            currentStep: $operation->current_step,
            failedStep: $operation->failed_step,
            errorCode: $operation->error_code,
            result: $operation->result,
            cancelRequested: $operation->cancel_requested_at !== null,
            attempts: $operation->attempts,
            triggeredBy: $operation->triggered_by,
            callerNodeId: $operation->callerNodeId(),
            callerNodeName: $operation->callerNodeId() === null ? null : $callerNodeName,
            createdAt: $operation->created_at?->format(DateTimeInterface::ATOM),
            startedAt: $operation->started_at?->format(DateTimeInterface::ATOM),
            finishedAt: $operation->finished_at?->format(DateTimeInterface::ATOM),
            pollAfterSeconds: self::pollAfterSeconds($operation),
            assistance: null,
            currentStepStartedAt: self::progressTime($operation, 'started_at'),
            currentStepObservedAt: self::progressTime($operation, 'observed_at'),
            error: is_array($failure) && is_string($failure['detail'] ?? null)
                ? ['code' => $operation->error_code, 'detail' => $failure['detail'],
                    ...($operation->error_code !== 'operation.timed_out' ? ['stderr_recorded' => ($failure['stderr_recorded'] ?? false) === true] : [])] : null,
            overdueSince: is_string($operation->state['overdue_since'] ?? null) ? $operation->state['overdue_since'] : null,
            holdWaitReason: self::holdWaitReason($operation),
            readyAt: is_string($operation->result['ready_at'] ?? null) ? $operation->result['ready_at'] : null,
        );
    }
}
