<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\NodeFacts\NodeFactKind;
use App\Models\Node;
use App\Models\NodeFact;
use Mockery;

/** Marks a Node as holding the Incus pool `orbit-instances`, as ContainerNodes reads it: its agent reports the Instance bridge's health. */
final class InstancePool
{
    public static function give(Node $node): void
    {
        NodeFact::query()->updateOrCreate(['node_id' => $node->id, 'kind' => NodeFactKind::Host, 'subject' => ''], [
            'digest' => str_repeat('b', 64), 'observed_at' => now(), 'received_at' => now(),
            'data' => ['os' => 'linux', 'arch' => 'x86_64', 'filesystems' => [], 'instance_bridge' => ['error_code' => null]],
        ]);
    }

    /** Keep an installed read fixture for actions other than the pool read. */
    public static function answer(?string $driver = 'zfs', ?int $nodeId = null, bool $keepOtherReads = false): void
    {
        $key = sodium_crypto_sign_seed_keypair(str_repeat('p', SODIUM_CRYPTO_SIGN_SEEDBYTES));
        config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($key))]);
        $bus = app(NodeReadBus::class);
        $reads = Mockery::mock(NodeReadBus::class);
        foreach (['capabilities', 'features', 'content', 'read'] as $method) {
            $reads->shouldReceive($method)->andReturnUsing($bus->{$method}(...));
        }
        $reads->shouldReceive('readAll')->andReturnUsing(static fn (int $node, array $orders, float $deadline): array => array_map(
            static function (SignedExecutorOrder $order) use ($driver, $node, $nodeId, $bus, $deadline, $keepOtherReads): ?array {
                $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
                if (($payload['action'] ?? null) !== 'incus.pool.read') {
                    return $keepOtherReads ? $bus->readAll($node, [$order], $deadline)[0] : null;
                }
                if ($driver === null || ($nodeId !== null && $node !== $nodeId) || ($payload['input']['pool'] ?? null) !== 'orbit-instances') {
                    return null;
                }

                return ['action' => 'incus.pool.read', 'operation' => $order->operation, 'target' => (string) $node, 'status' => 'output',
                    'stdout' => json_encode(['driver' => $driver], JSON_THROW_ON_ERROR)];
            }, $orders));
        app()->instance(NodeReadBus::class, $reads);
    }
}
