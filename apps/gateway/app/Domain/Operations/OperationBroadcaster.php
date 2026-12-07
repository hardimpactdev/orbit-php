<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Broadcasting\RustRecordOutbox;
use App\Domain\Instances\InstanceRecordBroadcaster;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\Power\ExecutorWake;
use App\Domain\Instances\Power\ExecutorWakeNotices;
use App\Domain\Instances\Power\InstanceWake;
use App\Models\Operation;

/**
 * Sends an operation's notices (docs/reference/events.mdx#operation): every change on the operation's own channel,
 * and its creation, status changes and cancel requests on `orbit`. A notice never carries input, steps, output, or the result.
 */
final readonly class OperationBroadcaster
{
    public function __construct(private RecordEventBroadcaster $broadcaster, private ExecutorWakeNotices $wakeNotices) {}

    public static function channel(int $operationId): string
    {
        return "operation.{$operationId}";
    }

    public function created(Operation $operation): void
    {
        $this->broadcast($operation, RecordEventType::OperationCreated);
    }

    public function changed(Operation $operation, bool $statusChanged): void
    {
        $this->broadcast($operation, RecordEventType::OperationUpdated, self::channel($operation->id));

        if ($statusChanged) {
            $this->broadcast($operation, RecordEventType::OperationUpdated);
        }
    }

    public static function usesWakeOutbox(Operation $operation): bool
    {
        return $operation->kind === InstanceWake::Kind && (ExecutorWake::enabled() || ExecutorPowerIntent::enabled()
            || ExecutorPowerIntent::managed($operation) || ExecutorWake::owns($operation));
    }

    public static function stagesProgressInTransaction(Operation $operation): bool
    {
        return self::usesWakeOutbox($operation) || self::usesRustRecordOutbox($operation);
    }

    private static function usesRustRecordOutbox(Operation $operation): bool
    {
        // A native Swamp run admitted by Rust shares the admission publisher through settlement.
        if ($operation->kind === 'analytics.update' && config()->boolean('orbit.rust_direct_broadcast')) {
            return data_get($operation->state, 'engine.owner') === 'rust'
                || data_get($operation->state, 'swamp_start.broadcast') === 'rust';
        }

        return InstanceRecordBroadcaster::usesRustOutbox($operation)
            || (in_array($operation->kind, ['database.read', 'database.write', 'database.import'], true)
                && data_get($operation->state, 'swamp_start.broadcast') === 'rust');
    }

    private function broadcast(Operation $operation, RecordEventType $type, string $channel = 'orbit'): void
    {
        if (in_array($operation->kind, Operation::PrivateHistoricalKinds, true)) {
            return;
        }
        $notice = self::notice($operation);
        if (self::usesWakeOutbox($operation)) {
            $this->wakeNotices->record($operation, $type, $notice, $channel);

            return;
        }
        if (self::usesRustRecordOutbox($operation)) {
            RustRecordOutbox::stage($type, $channel, array_values($notice));

            return;
        }
        $this->broadcaster->broadcast($type, $operation->id, $notice, $channel);
    }

    /** @return array{id: int, kind: string, target_type: string, target_id: int, status: string, sequence: int, current_step: string|null} */
    public static function notice(Operation $operation): array
    {
        return [
            'id' => $operation->id,
            'kind' => $operation->kind,
            'target_type' => $operation->target_type,
            'target_id' => $operation->target_id,
            'status' => $operation->status->value,
            'sequence' => $operation->sequence,
            'current_step' => $operation->current_step,
        ];
    }
}
