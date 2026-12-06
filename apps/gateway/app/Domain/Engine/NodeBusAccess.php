<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Shared\LifecycleStatus;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Carbon\Carbon;
use InvalidArgumentException;

/**
 * Which Node a machine bus connection is, and what it may do (ADR 0271; docs/reference/gateway-engine.md#authentication). A
 * Node holds no bus credential. `nats-server` hands each Node connection to the Gateway's auth callout, which applies the
 * Gateway API's rule: the connection's WireGuard address must belong to an active Node. The answer is a user JWT that may use
 * only that Node's subjects and lasts an hour; the client's reconnect then asks again, so a removed Node loses the bus.
 *
 * Every process on a Node shares its WireGuard address, so the address alone would admit an app or an agent shell as the
 * Node's executor. The guard on each Node therefore lets only root reach the bus: the boundary is root on the Node.
 */
final readonly class NodeBusAccess
{
    public const string Path = '/etc/orbit/executor/nats.json';

    public const string GuardPath = '/etc/orbit/executor/bus-guard.nft';

    /** The account every Node user joins: the one that holds the streams. */
    public const string Account = 'ORBIT';

    public const int LifetimeSeconds = 3600;

    /** The Gateway's bus address for an executor, or null when the Gateway has no engine key or no WireGuard address. */
    public static function url(): ?string
    {
        $address = GatewayBus::address();

        return $address === null ? null : 'nats://'.$address.':'.GatewayBus::port();
    }

    /**
     * The Node's nftables guard for the bus, or null without a bus: only root may open a connection to the Gateway's NATS port.
     * On the Gateway's own host the Gateway's runtime user may too: its processes join with the Gateway's key, not by address.
     * The executor's unit loads it before every start, replacing the previous table.
     */
    public static function guard(?string $gatewayUser = null): ?string
    {
        $url = self::url();
        if ($url === null) {
            return null;
        }
        $parts = parse_url($url);
        $host = is_array($parts) ? ($parts['host'] ?? '') : '';
        $port = is_array($parts) ? ($parts['port'] ?? 4222) : 4222;
        if ($gatewayUser !== null && preg_match('/\A[a-z_][a-z0-9_-]{0,31}\z/D', $gatewayUser) !== 1) {
            throw new InvalidArgumentException('The Gateway runtime user is not a plain account name.');
        }
        $users = $gatewayUser === null ? '0' : "{ 0, \"{$gatewayUser}\" }";

        return "# Managed by Orbit: only root may reach the machine bus (ADR 0271; docs/reference/gateway-engine.md#authentication).\n"
            ."destroy table inet orbit_bus_guard\ntable inet orbit_bus_guard {\n  chain output {\n"
            ."    type filter hook output priority 0; policy accept;\n"
            ."    ip daddr {$host} tcp dport {$port} meta skuid != {$users} reject with tcp reset\n  }\n}\n";
    }

    /**
     * The callout's answer to one authorization request from `nats-server`: a signed response with the Node's user JWT, a
     * signed refusal, or '' for a request it cannot read, which the server treats as a refusal.
     */
    /**
     * The Node an executor's own bus connection comes from: an active Node, or one whose removal is running or failed. A
     * node.remove reaches the departing Node's executor over the bus until its Hub cut, and a token's expiry, a reconnect or
     * a retry must not lose it: the Node keeps its own subjects only, until its record is deleted. HTTP, and the websocket
     * peers, keep requiring an active Node.
     */
    public static function executorNodeAt(string $address): ?Node
    {
        if (filter_var($address, FILTER_VALIDATE_IP) === false) {
            return null;
        }

        return Node::query()->where('wireguard_ip', $address)
            ->whereIn('status', [LifecycleStatus::Active->value, LifecycleStatus::Removing->value, LifecycleStatus::Failed->value])
            ->first();
    }

    public static function authorize(#[\SensitiveParameter] string $request): string
    {
        $claims = NatsCredentials::claims($request);
        $nats = is_array($claims['nats'] ?? null) ? $claims['nats'] : [];
        $userKey = $nats['user_nkey'] ?? null;
        $server = is_array($nats['server_id'] ?? null) ? ($nats['server_id']['id'] ?? null) : null;
        $client = is_array($nats['client_info'] ?? null) ? $nats['client_info'] : [];
        if (! is_string($userKey) || $userKey === '' || ! is_string($server) || $server === '') {
            return '';
        }
        $seed = GatewayBus::calloutSeed();
        $now = Carbon::now()->getTimestamp();
        $host = is_string($client['host'] ?? null) ? $client['host'] : '';
        $node = ($client['type'] ?? null) === 'nats' ? self::executorNodeAt($host) : RequireActiveWireGuardPeer::activeNodeAt($host);
        if (! $node instanceof Node) {
            logger()->warning('engine.bus_peer_refused', ['host' => $host]);

            return NatsCredentials::authorizationResponse($seed, $userKey, $server, $now, null, 'peer.identity_unknown');
        }
        $transport = $client['type'] ?? null;
        $opts = $nats['connect_opts'] ?? null;
        if (($client['kind'] ?? null) !== 'Client' || ! is_array($opts)) {
            return NatsCredentials::authorizationResponse($seed, $userKey, $server, $now, null, 'engine.connection_refused');
        }
        $credentials = array_intersect_key($opts, array_flip(['user', 'pass', 'auth_token', 'jwt', 'nkey', 'sig']));
        if ($transport === 'nats' && $credentials === []) {
            $jwt = NatsCredentials::userJwt($seed, $userKey, 'node-'.$node->id, self::Account, self::publish($node->id), self::subscribe($node->id),
                $now, $now + self::LifetimeSeconds);
        } elseif ($transport === 'websocket') {
            try {
                if (! is_int($client['id'] ?? null) || $client['id'] < 1) {
                    throw new InvalidArgumentException('engine.connection_refused');
                }
                [$role, $stream, $scope, $ttl] = self::realtimeIdentity($node, $credentials);
            } catch (\Throwable) {
                return NatsCredentials::authorizationResponse($seed, $userKey, $server, $now, null, 'engine.connection_refused');
            }
            // Both peers receive this server-assigned pair, including on reconnect.
            $name = "conn-{$role}-{$server}-{$client['id']}";
            // The same three subjects under each prefix, each fixed to this connection's stream, consumer and scope.
            $publish = [];
            foreach (GatewayBus::ClientPrefixes as $prefix) {
                array_push($publish, "{$prefix}.open.{$stream}.{$name}.{$scope}", "{$prefix}.INFO.{$stream}.{$name}", "{$prefix}.MSG.NEXT.{$stream}.{$name}");
            }
            $jwt = NatsCredentials::userJwt($seed, $userKey, $name, GatewayBus::RealtimeClientsAccount, $publish, ["_INBOX.{$name}.>"], $now,
                $now + min(self::LifetimeSeconds, $ttl), respond: false);
        } else {
            return NatsCredentials::authorizationResponse($seed, $userKey, $server, $now, null, 'engine.connection_refused');
        }

        return NatsCredentials::authorizationResponse($seed, $userKey, $server, $now, $jwt);
    }

    /**
     * @param  array<string, mixed>  $credentials
     * @return array{string, string, string, int}
     */
    private static function realtimeIdentity(Node $node, #[\SensitiveParameter] array $credentials): array
    {
        if ($credentials === [] || $credentials === ['user' => 'conn-client']) {
            if (! app(ExtensionStore::class)->enabled('conn')) {
                throw new InvalidArgumentException('extension.disabled');
            }

            return ['c', 'EVENTS', 'events', self::LifetimeSeconds];
        }
        $user = $credentials['user'] ?? null;
        if (count($credentials) === 1 && is_string($user) && preg_match('/\Aconn-profile:([0-9a-f]{32})\z/D', $user, $profileMatches) === 1) {
            $eventKey = $profileMatches[1];
            $ttl = app(NatsProfileAuthenticator::class)->authorizeProfileNats($node, $eventKey);
            if ($ttl < 1) {
                throw new InvalidArgumentException('engine.connection_refused');
            }

            return ['p', 'PROFILE_NOTICES', EngineBus::profileUpdatedSubject($eventKey), $ttl];
        }
        $password = $credentials['pass'] ?? null;
        if (count($credentials) !== 2 || ! is_string($user) || ! is_string($password)
            || preg_match('/\Aconn-target:(\S+):([1-9][0-9]*)\z/D', $user, $matches) !== 1
            || (string) (int) $matches[2] !== $matches[2]) {
            throw new InvalidArgumentException('engine.connection_refused');
        }
        [, $environment, $generation] = $matches;
        app(NatsTargetAuthenticator::class)->authorizeNats($node, $environment, (int) $generation, $password);

        return ['t', 'TARGET_NOTICES', EngineBus::revocationSubject($environment, (int) $generation), self::LifetimeSeconds];
    }

    /**
     * Only the Node's own inbox prefix: replies to its own requests and its order deliveries. Another Node's replies, such as its
     * content, never reach it. And the Node's own signed reads (docs/reference/executor.md#signed-reads), which only the Gateway
     * publishes; the user's one reply per request (`resp`) answers them.
     *
     * @return list<string>
     */
    public static function subscribe(int $node): array
    {
        return ["_INBOX.node-{$node}.>", "orbit.node.{$node}.reads"];
    }

    /**
     * Exactly what a Node's executor publishes: its own order consumer, acknowledgements, receipts, content and capability report.
     *
     * @return list<string>
     */
    public static function publish(int $node): array
    {
        return ['$JS.API.INFO', '$JS.API.STREAM.INFO.ORDERS', "\$JS.API.CONSUMER.INFO.ORDERS.node-{$node}", "\$JS.API.CONSUMER.MSG.NEXT.ORDERS.node-{$node}",
            "\$JS.ACK.ORDERS.node-{$node}.>", "orbit.receipts.{$node}", "\$JS.API.DIRECT.GET.KV_CONTENT.\$KV.CONTENT.n{$node}.>", "\$KV.NODES.n{$node}"];
    }
}
