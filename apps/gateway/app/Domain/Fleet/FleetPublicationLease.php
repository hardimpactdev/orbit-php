<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class FleetPublicationLease
{
    public static function tracks(string $kind): bool
    {
        return in_array($kind, ['fleet.rollout', 'fleet.cli_converge', 'node.converge'], true);
    }

    /** Called inside admission before any native work is dispatched. */
    public function admit(Operation $operation): void
    {
        if (! self::tracks($operation->kind)) {
            return;
        }

        $intent = array_map(ValidatedData::object(...), (array) ($operation->input['nodes'] ?? []));
        if ($operation->kind === 'fleet.cli_converge') {
            $intent = array_filter($intent, static fn (array $node): bool => ($node['release'] ?? null) !== null
                && ($node['skip_reason'] ?? null) === null && ($node['plan_error'] ?? null) === null);
        }
        $nodes = $operation->kind === 'node.converge' ? [$operation->target_id] : array_map(ValidatedData::integer(...), array_column($intent, 'node_id'));
        sort($nodes, SORT_NUMERIC);
        foreach (array_unique($nodes) as $node) {
            if (DB::table('fleet_publication_leases')->insertOrIgnore(['node_id' => $node, 'operation_id' => $operation->id]) !== 1) {
                throw new ResourceOperationException('operation.target_busy', 'A Node publication is already running.', 409);
            }
        }
    }

    /**
     * Release the lease once the Operation has ended and no native run can still write.
     * A receipt outcome means the worker finished. Otherwise the native-end rule decides:
     * a timed-out run with no recorded end, and an uncertain start, may still be writing.
     */
    public function settle(Operation $operation): void
    {
        if (! self::tracks($operation->kind) || ! $operation->status->terminal() || $this->mayStillWrite($operation)) {
            return;
        }

        DB::table('fleet_publication_leases')->where('operation_id', $operation->id)->delete();
    }

    private function mayStillWrite(Operation $operation): bool
    {
        $engine = $operation->state['engine'] ?? null;
        if (is_array($engine) && isset($engine['receipt_outcome'])) {
            return false;
        }

        return ! app(NativeRunCancellation::class)->settled($operation);
    }
}
