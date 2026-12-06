<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Models\Node;
use Carbon\CarbonImmutable;
use Throwable;

/**
 * The deadline for a container server restart deferred by an open Conn Server run (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change).
 * The Node stores the first deferral beside its phase digests. Past the deadline, a fresh deferral ends the current fleet pass for that Node.
 */
final readonly class NodeConvergeDeferral
{
    /** One hour from the first deferral. A later deferred converge keeps this instant. */
    public const int DeadlineSeconds = 3600;

    /**
     * @param  list<string>  $containers  the `conn_server_restart_deferred` identities of this converge
     */
    public function remember(int $nodeId, array $containers): void
    {
        $node = Node::query()->whereKey($nodeId)->lockForUpdate()->first();
        if ($node === null) {
            return;
        }
        $stored = $node->converge_deferral['since'] ?? null;
        $since = is_string($stored) && $this->since($node) !== null ? $stored : now()->utc()->toIso8601ZuluString();
        if ($node->converge_deferral === ['since' => $since, 'containers' => $containers]) {
            return;
        }
        $node->forceFill(['converge_deferral' => ['since' => $since, 'containers' => $containers]])->save();
    }

    public function clear(int $nodeId): void
    {
        Node::query()->whereKey($nodeId)->whereNotNull('converge_deferral')->update(['converge_deferral' => null]);
    }

    public function expired(Node $node): bool
    {
        $since = $this->since($node);

        return $since !== null && $since->addSeconds(self::DeadlineSeconds)->lessThanOrEqualTo(now());
    }

    /** @return list<string> */
    public function containers(Node $node): array
    {
        $containers = $node->converge_deferral['containers'] ?? null;

        return is_array($containers) ? array_values(array_filter($containers, is_string(...))) : [];
    }

    /**
     * Doctor's summary, and the fleet failure, naming each container whose open Conn Server run is still holding the restart.
     *
     * @param  list<string>  $containers
     */
    public function finding(Node $node, array $containers = []): string
    {
        $names = implode(', ', $containers !== [] ? array_values(array_filter($containers, is_string(...))) : $this->containers($node));

        return 'An open Conn Server run on '.($names !== '' ? $names : 'this Node').' has deferred the container server restart past one hour.';
    }

    private function since(Node $node): ?CarbonImmutable
    {
        $since = $node->converge_deferral['since'] ?? null;
        if (! is_string($since) || $since === '') {
            return null;
        }
        try {
            return CarbonImmutable::parse($since);
        } catch (Throwable) {
            return null;
        }
    }
}
