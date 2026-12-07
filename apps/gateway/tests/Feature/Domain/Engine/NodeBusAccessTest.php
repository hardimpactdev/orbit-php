<?php

declare(strict_types=1);

use App\Actions\Broadcasting\ShowRealtimeConfigAction;
use App\Domain\Engine\NatsProfileAuthenticator;
use App\Domain\Engine\NodeBusAccess;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\NodeExecutorInput;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Basis\Nats\NKeys\Base32;
use Basis\Nats\NKeys\SecretKey;
use Carbon\Carbon;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\NatsTestClient;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->seed = NatsCredentials::newSeed();
    config(['orbit.engine.nats.seed' => $this->seed, 'orbit.engine.nats.port' => 4222]);
});

/** An authorization request as `nats-server` sends it; the callout reads its claims without the server's signature. */
function busAuthRequest(string $host, string $userKey = 'UCONNECTION', string $server = 'NSERVER', string $transport = 'nats', array $options = []): string
{
    $part = static fn (array $value): string => rtrim(strtr(base64_encode(json_encode($value, JSON_THROW_ON_ERROR)), '+/', '-_'), '=');

    return $part(['typ' => 'JWT', 'alg' => 'ed25519-nkey']).'.'.$part(['iss' => $server, 'nats' => ['type' => 'authorization_request',
        'user_nkey' => $userKey, 'server_id' => ['id' => $server], 'client_info' => ['id' => 17, 'host' => $host, 'kind' => 'Client', 'type' => $transport], 'connect_opts' => $options]]).'.sig';
}

/** The claims of a JWT, after checking that the issuer seed signed it. */
function busSignedClaims(string $jwt, string $seed): array
{
    [$header, $body, $signature] = explode('.', $jwt);
    $public = sodium_crypto_sign_publickey_from_secretkey(SecretKey::fromSeed($seed)->value);
    expect(sodium_crypto_sign_verify_detached(base64_decode(strtr($signature, '-_', '+/')), "{$header}.{$body}", $public))->toBeTrue();

    return (array) NatsCredentials::claims($jwt);
}

it('gives an executor no bus address while the Gateway has no engine key', function (): void {
    config(['orbit.engine.nats.seed' => null]);

    expect(NodeBusAccess::url())->toBeNull()
        ->and(NodeBusAccess::guard())->toBeNull()
        ->and(GatewayBus::config())->toBeNull();
});

it('gives an executor only the Gateway\'s address, never a credential', function (): void {
    expect(NodeBusAccess::url())->toBe('nats://10.44.0.1:4222');
});

it('listens on the Gateway\'s WireGuard address alone, so the bus is never public', function (): void {
    expect(GatewayBus::config())->toContain("\nlisten: 10.44.0.1:4222\n")
        ->and(GatewayBus::config())->not->toContain('0.0.0.0');

    $this->gateway->forceFill(['wireguard_ip' => ''])->saveQuietly();

    expect(GatewayBus::config())->toBeNull()
        ->and(NodeBusAccess::url())->toBeNull();
});

it('sends every connection but the Gateway\'s user to the auth callout', function (): void {
    $config = (string) GatewayBus::config();
    $gateway = NatsCredentials::publicKey(GatewayBus::gatewaySeed());

    $realtime = NatsCredentials::publicKey(GatewayBus::realtimeSeed());
    expect($config)->toContain('issuer: '.NatsCredentials::publicKey($this->seed).", account: ORBIT, auth_users: [ {$gateway}, {$realtime} ]")
        ->and($config)->toContain("users: [ { nkey: {$gateway}, allowed_connection_types: [ STANDARD ] } ]")
        ->and($config)->not->toContain($this->seed);
});

it('admits an active Node\'s WireGuard address with a one-hour user limited to that Node\'s subjects', function (): void {
    Carbon::setTestNow('2026-11-19 12:00:00');
    $response = busSignedClaims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2')), $this->seed);
    $user = busSignedClaims($response['nats']['jwt'], $this->seed);
    $id = $this->node->id;

    expect($response['sub'])->toBe('UCONNECTION')
        ->and($response['aud'])->toBe('NSERVER')
        ->and($response['nats']['type'])->toBe('authorization_response')
        ->and($response['nats'])->not->toHaveKey('error')
        ->and($user['sub'])->toBe('UCONNECTION')
        ->and($user['aud'])->toBe('ORBIT')
        ->and($user['name'])->toBe("node-{$id}")
        ->and($user['exp'] - $user['iat'])->toBe(3600)
        ->and($user['nats']['sub']['allow'])->toBe(["_INBOX.node-{$id}.>", "orbit.node.{$id}.reads"])
        ->and($user['nats']['resp'])->toBe(['max' => 1, 'ttl' => 5_000_000_000])
        ->and($user['nats']['pub']['allow'])->toBe(['$JS.API.INFO', '$JS.API.STREAM.INFO.ORDERS', "\$JS.API.CONSUMER.INFO.ORDERS.node-{$id}",
            "\$JS.API.CONSUMER.MSG.NEXT.ORDERS.node-{$id}", "\$JS.ACK.ORDERS.node-{$id}.>", "orbit.receipts.{$id}",
            "\$JS.API.DIRECT.GET.KV_CONTENT.\$KV.CONTENT.n{$id}.>", "\$KV.NODES.n{$id}"]);
});

it('refuses an address that is no Node, or a Node that is neither active nor being removed', function (string $host, string $status): void {
    $this->node->forceFill(['status' => $status])->saveQuietly();
    $response = busSignedClaims(NodeBusAccess::authorize(busAuthRequest($host)), $this->seed);

    expect($response['nats'])->not->toHaveKey('jwt')
        ->and($response['nats']['error'])->toBe('peer.identity_unknown');
})->with([
    'a provisioning Node' => ['10.44.0.2', 'provisioning'],
    'unknown address' => ['10.44.0.99', 'removing'],
    'no address' => ['', 'removing'],
]);

it('keeps a departing Node\'s executor on its own subjects while its removal runs or after it failed, until the record goes', function (string $status): void {
    $this->node->forceFill(['status' => $status])->saveQuietly();
    $response = busSignedClaims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2')), $this->seed);
    $user = busSignedClaims($response['nats']['jwt'], $this->seed);
    $id = $this->node->id;

    expect($response['nats'])->not->toHaveKey('error')
        ->and($user['name'])->toBe("node-{$id}")
        ->and($user['nats']['sub']['allow'])->toBe(["_INBOX.node-{$id}.>", "orbit.node.{$id}.reads"]);
    $websocket = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2', transport: 'websocket')));
    expect($websocket['nats'])->not->toHaveKey('jwt');

    $this->node->delete();
    $gone = busSignedClaims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2')), $this->seed);
    expect($gone['nats']['error'])->toBe('peer.identity_unknown');
})->with(['removing', 'failed']);

it('answers nothing to a request it cannot read', function (string $request): void {
    expect(NodeBusAccess::authorize($request))->toBe('');
})->with(['not a JWT' => 'garbage', 'no connection key' => busAuthRequest('10.44.0.2', userKey: '')]);

it('lets only root on a Node reach the bus, with the guard loaded before every executor start', function (): void {
    expect(NodeBusAccess::guard())->toContain("destroy table inet orbit_bus_guard\n")
        ->toContain("ip daddr 10.44.0.1 tcp dport 4222 meta skuid != 0 reject with tcp reset\n")
        ->and(NodeExecutorInput::unit(busGuard: true))
        ->toContain("[Service]\nExecStartPre=/usr/sbin/nft -f /etc/orbit/executor/bus-guard.nft\nExecStart=/usr/local/libexec/orbit-executor serve\n");
});

it('admits the Gateway\'s runtime user beside root on the Gateway\'s own host, and no other user', function (): void {
    $manifest = tempnam(sys_get_temp_dir(), 'agent-');
    file_put_contents($manifest, json_encode(['commit' => str_repeat('a', 40), 'version' => '0.18.0', 'artifacts' => [
        'executor-linux-x86_64' => ['sha256' => str_repeat('b', 64), 'url' => 'https://artifacts.example/executor'],
    ]], JSON_THROW_ON_ERROR));
    app()->instance(AgentDelivery::class, new AgentDelivery($manifest, '/unused'));
    config(['orbit.executor.public_keys' => ['k']]);
    foreach ([$this->gateway, $this->node] as $node) {
        $node->forceFill(['architecture' => 'x86_64', 'ssh_host_fingerprint' => 'SHA256:fixture'])->saveQuietly();
        $node->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
    }

    $gateway = NodeExecutorInput::for($this->gateway->refresh());
    $vpn = NodeExecutorInput::for($this->node->refresh());

    expect($gateway['bus_guard'])->toContain("ip daddr 10.44.0.1 tcp dport 4222 meta skuid != { 0, \"orbit\" } reject with tcp reset\n")
        ->and($gateway['unit'])->toContain('ExecStartPre=/usr/sbin/nft')
        ->and($vpn['bus_guard'])->toContain('meta skuid != 0 reject')
        ->and($vpn['unit'])->toContain('ExecStartPre=/usr/sbin/nft');
    @unlink($manifest);
});

it('reads back a seed whose last byte, the CRC high byte, is zero', function (): void {
    // The case of basis-company/nats.php#148, whose Base32 decoder dropped trailing zero bytes before 1.2.8.
    $seed = 'SUANHX7HCQRNFZF74KIQOS6AS7WMUG6O3EZLRAJSQ2QM4EUANLQRL24XAA';

    expect(bin2hex((new Base32)->decode($seed)))->toBe('9500d3dfe71422d2e4bfe291074bc097ecca1bced932b8813286a0ce12806ae115eb9700')
        ->and(strlen(SecretKey::fromSeed($seed)->value))->toBe(SODIUM_CRYPTO_SIGN_SECRETKEYBYTES);
});

it('grants a websocket peer only the record stream and its own consumer', function (): void {
    $client = NatsTestClient::install();
    app(ExtensionStore::class)->set('conn', true);
    $reply = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2', transport: 'websocket')));
    $jwt = NatsCredentials::claims($reply['nats']['jwt']);
    $name = 'conn-c-NSERVER-17';
    expect($jwt['name'])->toBe($name)
        ->and($jwt['aud'])->toBe('RELAY_CLIENTS')
        ->and($jwt['nats']['sub']['allow'])->toBe(["_INBOX.{$name}.>"])
        ->and($jwt['nats']['pub']['allow'])->toBe([
            "nats.open.EVENTS.{$name}.events", "nats.INFO.EVENTS.{$name}", "nats.MSG.NEXT.EVENTS.{$name}",
            // The temporary alias for conn-server 0.6.6, fixed to the same stream, consumer and scope.
            "relay.open.EVENTS.{$name}.events", "relay.INFO.EVENTS.{$name}", "relay.MSG.NEXT.EVENTS.{$name}",
        ])
        ->and($jwt['nats'])->not->toHaveKey('resp')
        ->and($client->requests)->toBe([]);
    app(ExtensionStore::class)->set('conn', false);
    $reply = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2', transport: 'websocket')));
    expect($reply['nats'])->not->toHaveKey('jwt');
});

it('refuses executor role confusion', function (string $transport, array $opts): void {
    $reply = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest('10.44.0.2', transport: $transport, options: $opts)));
    expect($reply['nats'])->not->toHaveKey('jwt');
})->with([['websocket', ['user' => 'executor']], ['nats', ['auth_token' => 'test']], ['nats', ['user' => 'conn-client']], ['', []]]);

it('only enables the websocket port with both TLS files', function (): void {
    config(['orbit.engine.nats.ws_cert' => '/etc/nats/cert.pem']);
    expect(GatewayBus::config())->not->toContain('websocket {');
    config(['orbit.engine.nats.ws_key' => '/etc/nats/key.pem']);
    expect(GatewayBus::config())->toContain('same_origin: true, listen: 10.44.0.1:4223, tls { cert_file: "/etc/nats/cert.pem", key_file: "/etc/nats/key.pem"')
        ->and(app(ShowRealtimeConfigAction::class)->execute()->toArray())
        ->toMatchArray(['nats_url' => 'wss://10.44.0.1:4223', 'relay_url' => 'wss://10.44.0.1:4223']);
    config(['orbit.engine.nats.ws_key' => '']);
    expect(app(ShowRealtimeConfigAction::class)->execute()->toArray())->not->toHaveKeys(['nats_url', 'relay_url']);
});

it('adds the canonical prefix beside the conn-server 0.6.6 prefix inside the accounts that hold the retained streams', function (): void {
    $config = (string) GatewayBus::config();
    $imports = [];
    foreach (['nats', 'relay'] as $prefix) {
        expect($config)->toContain("{ service: \"{$prefix}.open.>\", accounts: [RELAY_CLIENTS] }");
        $imports[] = "{ service: { account: RELAY, subject: \"{$prefix}.open.>\" } }";
    }
    foreach (['EVENTS', 'TARGET_NOTICES', 'PROFILE_NOTICES'] as $stream) {
        foreach (['INFO' => 'singleton', 'MSG.NEXT' => 'stream'] as $operation => $response) {
            expect($config)->toContain("{ service: \"\$JS.API.CONSUMER.{$operation}.{$stream}.*\", accounts: [RELAY_CLIENTS], response_type: {$response} }");
            foreach (['nats', 'relay'] as $prefix) {
                $imports[] = "{ service: { account: RELAY, subject: \"\$JS.API.CONSUMER.{$operation}.{$stream}.*\" }, to: \"{$prefix}.{$operation}.{$stream}.*\" }";
            }
        }
    }
    // JetStream stores streams per account: the account names and the Gateway's user there are the ones deployed before
    // `orbit-nats`, so neither an upgrade nor a rollback loses the retained streams or the user's key.
    $user = NatsCredentials::publicKey(NatsCredentials::userSeed($this->seed, 'gateway-relay'));
    expect($config)->toContain('  RELAY_CLIENTS { jetstream: disabled, imports: ['.implode(', ', $imports)."] }\n")
        ->and($config)->toContain("  RELAY { jetstream: enabled, users: [ { nkey: {$user}, allowed_connection_types: [ STANDARD ] } ], exports: [")
        ->and(GatewayBus::realtimeSeed())->toBe(NatsCredentials::userSeed($this->seed, 'gateway-relay'));
});

it('refuses websocket peers after removal and unknown addresses', function (string $host): void {
    $this->node->forceFill(['status' => 'removing'])->saveQuietly();
    $reply = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest($host, transport: 'websocket')));
    expect($reply['nats']['error'])->toBe('peer.identity_unknown')->and($reply['nats'])->not->toHaveKey('jwt');
})->with(['10.44.0.2', '10.44.0.99']);

it('pins the WSS listener to a distinct transport-aware callout issuer', function (): void {
    $request = busAuthRequest('10.44.0.2');
    $legacy = busSignedClaims(NodeBusAccess::authorize($request), $this->seed);
    config(['orbit.engine.nats.ws_cert' => '/cert', 'orbit.engine.nats.ws_key' => '/key']);
    $seed = GatewayBus::calloutSeed();
    $issuer = NatsCredentials::publicKey($seed);
    $response = busSignedClaims(NodeBusAccess::authorize($request), $seed);
    expect($legacy['iss'])->not->toBe($issuer)
        ->and(GatewayBus::config())->toContain("issuer: {$issuer},")->not->toContain('issuer: '.$legacy['iss'])
        ->and($response['iss'])->toBe($issuer)
        ->and(busSignedClaims($response['nats']['jwt'], $seed)['iss'])->toBe($issuer);
});

it('authorizes conn-profile websocket clients and caps JWT expiry to remaining binding lifetime', function (): void {
    $eventKey = str_repeat('ab', 16);
    app()->instance(NatsProfileAuthenticator::class, new readonly class($eventKey) implements NatsProfileAuthenticator
    {
        public function __construct(private string $expectedKey) {}

        public function authorizeProfileNats(Node $peer, string $eventKey): int
        {
            if ($eventKey !== $this->expectedKey) {
                throw new InvalidArgumentException('wrong key');
            }

            return 420;
        }
    });

    $reply = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest(
        '10.44.0.2',
        transport: 'websocket',
        options: ['user' => "conn-profile:{$eventKey}"],
    )));
    expect($reply['nats'])->toHaveKey('jwt');
    $claims = NatsCredentials::claims($reply['nats']['jwt']);
    expect($claims['sub'])->toStartWith('U')
        ->and($claims['nats']['pub']['allow'])->toContain("nats.open.PROFILE_NOTICES.conn-p-NSERVER-17.orbit.conn.profile.{$eventKey}.updated")
        ->and($claims['nats']['pub']['allow'])->toContain('nats.MSG.NEXT.PROFILE_NOTICES.conn-p-NSERVER-17')
        ->and($claims['nats']['sub']['allow'])->toBe(['_INBOX.conn-p-NSERVER-17.>'])
        ->and($claims['exp'] - $claims['iat'])->toBe(420);

    // Wrong key is refused
    $wrong = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest(
        '10.44.0.2',
        transport: 'websocket',
        options: ['user' => 'conn-profile:'.str_repeat('cd', 16)],
    )));
    expect($wrong['nats'])->not->toHaveKey('jwt');

    // Extra password is refused
    $withPass = NatsCredentials::claims(NodeBusAccess::authorize(busAuthRequest(
        '10.44.0.2',
        transport: 'websocket',
        options: ['user' => "conn-profile:{$eventKey}", 'pass' => 'nope'],
    )));
    expect($withPass['nats'])->not->toHaveKey('jwt');
});
