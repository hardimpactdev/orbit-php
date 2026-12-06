<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;

final readonly class RustPeerDnsAdmission
{
    private const string Configuration = '/etc/wireguard/orbit.conf';

    private const string Marker = '/etc/wireguard/orbit.dns-link';

    public function __construct(private RustReceiptPlan $worker) {}

    /** The actions one peer's DNS refresh needs.
     * @var list<string>
     */
    public const array Actions = ['wireguard.link.read', 'file.read', 'wireguard.dns_hook.ensure', 'file.ensure', 'resolved.link.ensure', 'resolved.query.read'];

    /** @var list<string> */
    public const array Features = ['wireguard.dns_hook.insert'];

    /**
     * `$kind` and `$owned` let an Operation that owns its plan, such as node.remove, compose these steps.
     *
     * @param  array<string, mixed>  $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(int $node, array $intent, string $kind = 'fleet.peer_dns', bool $owned = false): ?array
    {
        if (! $this->worker->available($kind, $node, [
            'wireguard.link.read', 'file.read', 'wireguard.dns_hook.ensure', 'file.ensure', 'resolved.link.ensure', 'resolved.query.read',
        ], ['wireguard.dns_hook.insert'], owned: $owned)) {
            return null;
        }
        $key = ValidatedData::string($intent['public_key']);
        $reads = $this->worker->read($node, [
            'link' => ['wireguard.link.read', ['interface' => 'orbit']],
            'config' => ['file.read', ['path' => self::Configuration]],
            'uplink' => ['resolved.query.read', ['name' => 'example.com', 'link' => 'orbit']],
        ]);
        if (($reads['link']['up'] ?? null) !== true || ($reads['link']['public_key'] ?? null) !== $key
            || ($reads['config']['type'] ?? null) !== 'file' || ($reads['config']['uid'] ?? null) !== 0
            || ! is_string($digest = $reads['config']['sha256'] ?? null) || preg_match('/\A[0-9a-f]{64}\z/', $digest) !== 1) {
            throw new ResourceOperationException('vpn.peer_dns_state_unsupported', 'The live WireGuard peer and its configuration could not be verified.', 409);
        }
        if (($reads['uplink']['on_link'] ?? null) !== false) {
            throw new ResourceOperationException('vpn.peer_dns_uplink_missing', 'The peer could not resolve a public name on its uplink.', 409);
        }
        $server = ValidatedData::string($intent['server']);
        $domains = ValidatedData::stringList($intent['domains']);
        $marker = "orbit\n".$server."\n".implode("\n", $domains)."\n";

        $steps = [
            'dns-hook' => ['action' => 'wireguard.dns_hook.ensure', 'input' => [
                'interface' => 'orbit', 'configuration' => self::Configuration,
                'lock' => '/run/lock/orbit-wireguard-peer.lock',
                'recovery_markers' => ['/etc/wireguard/.orbit.peer-transaction', '/etc/wireguard/.orbit.native-network-transaction'],
                'public_key' => $key, 'from_sha256' => $digest, 'server' => $server, 'domains' => $domains,
            ]],
            'dns-marker' => ['action' => 'file.ensure', 'input' => [
                'path' => self::Marker, 'state' => 'file',
                'content' => ['blob' => ['base64' => base64_encode($marker)]],
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'],
            ]],
            'dns-policy' => ['action' => 'resolved.link.ensure', 'input' => [
                'link' => 'orbit', 'servers' => [$server], 'domains' => array_map(static fn (string $domain): string => '~'.$domain, $domains),
                'default_route' => false,
            ]],
            'private-resolution' => ['action' => 'resolved.query.read', 'input' => ['name' => $intent['probe'], 'link' => 'orbit'], 'expect' => ['on_link' => true]],
            'public-resolution' => ['action' => 'resolved.query.read', 'input' => ['name' => 'example.com', 'link' => 'orbit'], 'expect' => ['on_link' => false]],
        ];
        // Reserve wire space for the largest Operation ID and expiry before binding the signed path.
        foreach (['dns-hook', 'dns-policy'] as $name) {
            $step = $steps[$name];
            $payload = ExecutorOrderSigner::payload($step['action'], (string) $node, (string) $node,
                PHP_INT_MAX.':'.$name, str_repeat('0', 32), PHP_INT_MAX, input: $step['input']);
            if (strlen(base64_encode($payload)) + 1 + strlen(base64_encode(str_repeat('0', SODIUM_CRYPTO_SIGN_BYTES))) > ExecutorOrderSigner::MaxWireBytes) {
                return null;
            }
        }

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $plan */
    public function bind(Operation $operation, array $plan): void
    {
        $this->worker->bind($operation, $plan);
    }
}
