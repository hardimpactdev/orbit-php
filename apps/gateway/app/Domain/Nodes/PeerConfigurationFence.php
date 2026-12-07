<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;

/** Serializes admission of writers of a Node's WireGuard peer configuration. */
final readonly class PeerConfigurationFence
{
    public const array Kinds = ['fleet.peer_dns', 'node.converge', 'node.remove'];

    /**
     * @template T
     *
     * @param  list<int>  $nodes
     * @param  Closure(): T  $write
     * @return ($kind is null ? T : T|Operation)
     */
    public function hold(array $nodes, Closure $write, ?string $kind = null): mixed
    {
        if ($nodes === []) {
            return $write();
        }

        // Admissions publish durable Operation ownership before releasing these
        // process locks. Synchronous repair keeps its lock until the call ends.
        $directory = config()->string('orbit.home').'/peer-configuration-locks';
        File::ensureDirectoryExists($directory, 0700, true);
        $handles = [];
        sort($nodes, SORT_NUMERIC);
        try {
            foreach (array_unique($nodes) as $node) {
                $handle = fopen($directory.'/'.$node.'.lock', 'c');
                if ($handle === false) {
                    throw new \RuntimeException('Cannot open the WireGuard peer configuration lock.');
                }
                $handles[] = $handle;
                if (! flock($handle, LOCK_EX | LOCK_NB)) {
                    throw self::busy();
                }
            }

            if ($kind !== null && ($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
                return $existing;
            }
            // Wait out an outer admission transaction that released its process
            // lock before committing. Release the database writer before remote I/O.
            DB::transaction(static function () use ($nodes): void {
                // Each way an Operation stays open is read through its own index, so historical converges are never scanned.
                $operations = collect([
                    Operation::query()->forceIndex('operations_status_id_index')->whereIn('status', OperationStatus::openValues())->whereIn('kind', self::Kinds),
                    Operation::query()->forceIndex('operations_lock_key_unique')->whereNotNull('lock_key')
                        ->whereIn('kind', self::Kinds)->whereNotNull('state->native_timeout'),
                ])->flatMap(static fn (Builder $query) => $query->get())->unique('id');

                foreach ($operations as $operation) {
                    if (! $operation->status->terminal() || ExpireOperationAction::awaitsSettlement($operation)) {
                        $held = ValidatedData::integerList($operation->input['peer_configuration_nodes'] ?? self::previousScope($operation));
                        if (array_intersect($nodes, $held) !== []) {
                            throw self::busy();
                        }
                    }
                }
            });

            return $write();
        } finally {
            foreach (array_reverse($handles) as $handle) {
                fclose($handle);
            }
        }
    }

    private static function busy(): ResourceOperationException
    {
        return new ResourceOperationException('vpn.peer_dns_busy', 'Another Operation owns the WireGuard peer configuration.', 409);
    }

    /** @return list<int> */
    private static function previousScope(Operation $operation): array
    {
        $node = $operation->node_id;
        $target = $node === null ? [] : [$node];

        return match ($operation->kind) {
            'node.remove' => ValidatedData::integerList($operation->input['participant_node_ids'] ?? $target),
            'node.converge' => data_get($operation->input, '_converge.network.base') === true ? [] : $target,
            default => $target,
        };
    }
}
