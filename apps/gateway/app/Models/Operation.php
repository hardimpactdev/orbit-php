<?php

declare(strict_types=1);

namespace App\Models;

use App\Domain\Fleet\FleetPublicationLease;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Operations\RouteWriteNodes;
use App\Infrastructure\Swamp\NativeRunStepTimes;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Support\Carbon;

/**
 * One long operation, started on the `operation-starts` queue and recorded by jobs on the `operations` queue, as named steps (docs/reference/operations.md).
 * `lock_key` holds the target from the start request to the terminal status; `state` keeps the values that one
 * step hands to the steps after it, so a resumed operation continues where it stopped. `state` never leaves the
 * Gateway.
 *
 * @property int|null $parent_operation_id
 * @property int $operation_version
 * @property array<string,int>|null $child_versions
 * @property int $id
 * @property string $kind
 * @property string|null $idempotency_key Never prune a keyed operation when ADR 0218 adds retention.
 * @property string|null $idempotency_fingerprint
 * @property string|null $idempotency_secret_verifier
 * @property string $target_type
 * @property int $target_id
 * @property int|null $node_id
 * @property string|null $lock_key
 * @property array<string, mixed> $input
 * @property array<string, mixed>|null $state
 * @property list<int>|null $write_nodes The Nodes a Route write changes files on (RouteWriteNodes::of), kept from its input on every save.
 * @property array<string, mixed>|null $result
 * @property array<string, mixed>|null $executor_result The executor's result line for this Operation's order (ADR 0266), written once by the agent view subscriber.
 * @property int|null $executor_result_received_us Gateway receipt time in Unix microseconds, written with the first result.
 * @property int|null $executor_accepted_us Gateway receipt time in Unix microseconds, written with the first acceptance.
 * @property OperationStatus $status
 * @property int $sequence
 * @property string|null $current_step
 * @property string|null $failed_step
 * @property string|null $error_code
 * @property int $attempts
 * @property string|null $worker
 * @property string|null $triggered_by
 * @property string|null $request_id
 * @property Carbon|null $cancel_requested_at
 * @property Carbon|null $dispatched_at
 * @property Carbon|null $started_at
 * @property Carbon|null $finished_at
 * @property Carbon|null $created_at
 * @property Carbon|null $updated_at
 * @property-read string|null $caller_node_name
 */
final class Operation extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $hidden = ['idempotency_secret_verifier'];

    /** @var list<string> */
    #[\Override]
    protected $fillable = [
        'kind',
        'operation_version',
        'parent_operation_id',
        'child_versions',
        'idempotency_key',
        'idempotency_fingerprint',
        'idempotency_secret_verifier',
        'target_type',
        'target_id',
        'node_id',
        'lock_key',
        'input',
        'state',
        'result',
        'status',
        'sequence',
        'current_step',
        'failed_step',
        'error_code',
        'attempts',
        'worker',
        'triggered_by',
        'request_id',
        'cancel_requested_at',
        'dispatched_at',
        'started_at',
        'finished_at',
    ];

    public function callerNodeId(): ?int
    {
        $caller = $this->input['caller_node_id'] ?? null;

        return is_int($caller) ? $caller : null;
    }

    /** @param Builder<self> $query */
    public function scopeWithCallerNodeName(Builder $query): void
    {
        $query->addSelect(['caller_node_name' => Node::query()->select('name')->whereColumn('nodes.id', 'operations.input->caller_node_id')]);
    }

    /**
     * Leaves out a nested clone's fleet wait (`instance.fleet`): it holds no lock and blocks no work on its Instance, and a destroy or a
     * sleep cancels it.
     *
     * @param  Builder<self>  $query
     */
    public function scopeExceptFleetWait(Builder $query): void
    {
        $query->where('kind', '!=', 'instance.fleet');
    }

    /**
     * Leaves out a task copy's cancel (`tasks.cancel`) while it waits for the copy's destroy: it holds no lock and blocks no work on
     * its group, as when it ended at its admission (TaskEnd). The copy's own guards still see the destroy.
     *
     * @param  Builder<self>  $query
     */
    public function scopeExceptCancelWait(Builder $query): void
    {
        $query->where('kind', '!=', 'tasks.cancel');
    }

    /** @param Builder<self> $query */
    public function scopePubliclyVisible(Builder $query): void
    {
        $query->whereNotIn('kind', OperationKinds::PrivateConnKinds);
    }

    #[\Override]
    public function resolveRouteBinding($value, $field = null): ?self
    {
        $query = self::query()->withCallerNodeName()->where($field ?? $this->getRouteKeyName(), $value);
        if (request()->routeIs('operation:direct:*')) {
            $query->where('kind', '!=', OperationKinds::ConnLaunch);
        } else {
            $query->publiclyVisible();
        }

        return $query->first();
    }

    #[\Override]
    protected static function booted(): void
    {
        // Every path that ends an Operation saves its status here, so none leaves a step `running`.
        self::saving(static function (self $operation): void {
            if ($operation->isDirty('status') && $operation->status->terminal()) {
                $operation->state = NativeRunStepTimes::settle($operation->state, $operation->status);
            }
            // The engine bind reads a Route write's Nodes from this column, never its input (RouteWriteNodes::refuseEngineBeside).
            if ($operation->isDirty(['kind', 'input'])) {
                $operation->write_nodes = match (true) {
                    // A whole-Node Caddy publication writes its one Node's Caddyfile.
                    $operation->kind === 'route.caddy_converge' => is_int($operation->node_id) ? [$operation->node_id] : null,
                    RoutePublicationHolds::tracks($operation->kind) => RouteWriteNodes::of($operation->input ?? []),
                    default => null,
                };
            }
        });
        // The same save releases a Node publication lease. OperationStore::change is not the only writer of a terminal status.
        self::saved(static function (self $operation): void {
            if ($operation->wasChanged('status') && $operation->status->terminal()) {
                app(FleetPublicationLease::class)->settle($operation);
            }
        });
    }

    /** @return array<string, string> */
    protected function casts(): array
    {
        return [
            'idempotency_secret_verifier' => 'encrypted',
            'target_id' => 'integer',
            'node_id' => 'integer',
            'input' => 'array',
            'state' => 'array',
            'write_nodes' => 'array',
            'result' => 'array',
            'executor_result' => 'array',
            'executor_result_received_us' => 'integer',
            'executor_accepted_us' => 'integer',
            'status' => OperationStatus::class,
            'sequence' => 'integer',
            'attempts' => 'integer',
            'operation_version' => 'integer',
            'parent_operation_id' => 'integer',
            'child_versions' => 'array',
            'cancel_requested_at' => 'datetime',
            'dispatched_at' => 'datetime',
            'started_at' => 'datetime',
            'finished_at' => 'datetime',
        ];
    }
}
