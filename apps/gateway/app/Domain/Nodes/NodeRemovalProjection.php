<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationTimeout;
use App\Domain\Routes\RouteExecutionProof;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Terminal database projection only; no live input endpoint or host verification. */
final readonly class NodeRemovalProjection implements DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationTimeout
{
    public function input(Operation $operation): array
    {
        return ['intent' => $operation->input['intent'], 'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $raw = ValidatedData::object($data['result'] ?? []);

        return $this->project(
            $operation,
            $data,
            NativeRunResult::stepStatus($raw, 'Confirm Node removal') === 'succeeded',
            NativeRunResult::stepStatus($raw, 'Log in to departing Node-0') !== 'succeeded',
        );
    }

    /** @param array<string, mixed> $data */
    private function project(Operation $operation, array $data, bool $confirmed, bool $offline): Operation
    {
        return DB::transaction(function () use ($operation, $data, $confirmed, $offline): Operation {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            $terminal = $operation->status->terminal();
            $raw = ValidatedData::object($data['result'] ?? []);
            $intent = ValidatedData::object($operation->input['intent']);
            $result = ($data['status'] ?? null) === 'succeeded' && $confirmed
                ? ['schema_version' => 1, 'node_id' => $intent['node_id'], 'name' => $intent['name'], 'removed' => true,
                    'offline' => $offline, 'roles_shed' => array_column(RouteExecutionProof::objects($intent['roles']), 'role'),
                    'retained_on_node' => [...ValidatedData::stringList($intent['preserved_on_node']), ...($offline ? ValidatedData::stringList($intent['retained_on_node']) : [])],
                    'follow_up' => $offline ? 'Discard the Node or clear the reported retained artifacts when it is reachable.' : null,
                    ...(is_array($intent['peer_dns_pending'] ?? null) && $intent['peer_dns_pending'] !== []
                        ? ['peer_dns_pending' => $intent['peer_dns_pending']] : [])]
                : array_intersect_key($raw, array_flip(['error_code']));
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if ($terminal) {
                return $projected;
            }
            $snapshot = ValidatedData::object($operation->input['_node_removal']);
            if ($data['status'] === 'succeeded' && ($result['removed'] ?? false) === true) {
                app(NodeRemovalRecords::class)->remove($snapshot, $result);
            } elseif (in_array($data['status'], ['failed', 'cancelled', 'interrupted'], true)) {
                app(NodeRemovalRecords::class)->fail($snapshot, ValidatedData::nullableString($data['error_code'] ?? null));
            }

            return $projected;
        });
    }

    public function applyReceipt(Operation $operation): void
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? null);
        $outcome = ValidatedData::object($engine['receipt_outcome']);
        $status = ValidatedData::string($outcome['status']);
        if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
            || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $code = match (true) {
            ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
            $status === 'failed' => 'operation.native_failed',
            default => null,
        };
        $this->project($operation, [
            ...(new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
            'status' => $status,
            'error_code' => $code,
            'result' => $code === null ? [] : ['error_code' => $code],
        ], confirmed: $status === 'succeeded', offline: (data_get($operation->input, 'intent.offline') ?? data_get($operation->input, 'offline')) === true);
    }

    public function timedOut(Operation $operation): void
    {
        app(NodeRemovalRecords::class)->fail(ValidatedData::object($operation->input['_node_removal']), $operation->error_code);
    }
}
