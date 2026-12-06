<?php

declare(strict_types=1);

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\NodeWireGuardHubInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RustNodeRemovalPlan;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Http;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

const NODE_REMOVE_ACTIONS = [
    'config.apply', 'directory.discard', 'directory.read', 'dns.private.query', 'file.ensure', 'file.read', 'ssh.authorized_key.ensure',
    'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read', 'ufw.ensure_rule', 'ufw.rule.list', 'wireguard.key.read',
    'wireguard.link.read', 'wireguard.peers.ensure', 'wireguard.peers.read',
];

const NODE_REMOVE_FEATURES = ['file.ensure.path_guard', 'ssh.authorized_key.ensure_absent', 'systemd.unit.read_runtime',
    'systemd.unit.read_template', 'ufw.ensure_rule_tuple'];

beforeEach(function (): void {
    $database = TestOrbitHome::scratch('node-remove-plan.sqlite');
    File::ensureDirectoryExists(dirname($database));
    touch($database);
    config([
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())),
    ]);
    DB::connection()->setDatabaseName($database);
    $store = stat($database);
    Http::fake(['*/engine/local-plans' => Http::response(['plans' => ['node.remove.r1'], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
    $node = static fn (string $name, string $ip, string $key): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'tld' => $name,
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit', 'wireguard_public_key' => $key,
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->hubKey = base64_encode(str_repeat('h', 32));
    $this->departingKey = base64_encode(str_repeat('d', 32));
    $this->hub = $node('hub', '10.44.0.1', $this->hubKey);
    $this->hub->roles()->create(['role' => RoleName::Vpn, 'status' => 'active']);
    $this->departing = $node('departing', '10.44.0.2', $this->departingKey);
    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturn(new Payload(json_encode([
        'actions' => NODE_REMOVE_ACTIONS, 'node_targets' => NODE_REMOVE_ACTIONS, 'features' => NODE_REMOVE_FEATURES,
    ], JSON_THROW_ON_ERROR)));
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
});

/** @param array<string, mixed> $answers keyed by "action path-unit-name-interface-or-prefix"; a missing key fails the read */
function nodeRemoveReads(array $answers): void
{
    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(static function (int $node, array $orders) use ($answers): array {
        return array_map(static function (SignedExecutorOrder $order) use ($node, $answers): array {
            $payload = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
            $input = $payload['input'] ?? [];
            $key = $payload['action'].' '.($input['path'] ?? $input['unit'] ?? $input['name'] ?? $input['interface'] ?? $input['comment_prefix'] ?? '');

            return array_key_exists($key, $answers)
                ? ['status' => 'output', 'action' => $payload['action'], 'target' => (string) $node, 'operation' => $order->operation,
                    'stdout' => json_encode($answers[$key], JSON_THROW_ON_ERROR)]
                : ['status' => 'failed', 'action' => $payload['action'], 'target' => (string) $node, 'operation' => $order->operation];
        }, $orders);
    });
}

/** @return array<string, mixed> */
function nodeRemoveFile(string $content): array
{
    return ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $content), 'uid' => 0, 'gid' => 0, 'mode' => '0600',
        'content' => ['base64' => base64_encode($content)], 'size' => strlen($content)];
}

/** @return array<string, mixed> */
function nodeRemoveIntent(Node $hub, array $fields = []): array
{
    $before = "host-record=gateway.orbit,10.44.0.9\nhost-record=departing,10.44.0.2\n";

    return [
        'roles' => [], 'metrics_files' => [], 'peers' => [], 'router_rules' => [],
        'public_ssh' => ['rule' => ['action' => 'allow', 'route' => false, 'source' => 'any', 'destination' => 'any', 'port' => '22', 'protocol' => 'tcp', 'comment' => 'orbit:public-ssh']],
        'footprints' => ['units' => ['orbit-agent.service'], 'files' => [['path' => '/usr/local/bin/orbit-agent']], 'directories' => [['path' => '/etc/orbit/agent']]],
        'managed_keys' => ['ssh-ed25519 AAAAgateway gateway', 'ssh-ed25519 AAAAswamp swamp'],
        'hub' => [['hub_id' => $hub->id, 'config' => "[Interface]\n", 'port' => 51820]],
        'dns' => [['node_id' => $hub->id, 'before' => ['records' => $before, 'catalog' => "{}\n"],
            'after' => ['records' => "host-record=gateway.orbit,10.44.0.9\n", 'catalog' => "{}\n"]]],
        ...$fields,
    ];
}

/** @return array<string, mixed> the live reads of a healthy online removal */
function nodeRemoveLive(Node $departing, string $hubKey, string $departingKey, bool $peerPresent = true, string $catalog = "{}\n"): array
{
    $peers = [$hubKey === 'x' ? 'x' : base64_encode(str_repeat('n', 32)) => ['10.44.0.9/32']];
    if ($peerPresent) {
        $peers[$departingKey] = ['10.44.0.2/32'];
    }

    return [
        'file.read /' => ['state' => 'present', 'type' => 'directory'],
        'ufw.rule.list orbit:task-vms-' => ['rules' => [
            ['route' => false, 'action' => 'allow', 'source' => 'any', 'destination' => 'any', 'port' => '67', 'protocol' => 'udp', 'comment' => 'orbit:task-vms-dhcp'],
            ['unaddressable' => true, 'comment' => 'orbit:task-vms-dns-tcp'],
        ]],
        'ufw.rule.list orbit:task-containers-' => ['rules' => []],
        'systemd.unit.read orbit-agent.service' => ['load_state' => 'loaded', 'active_state' => 'active'],
        'file.read /usr/local/bin/orbit-agent' => ['state' => 'present', 'type' => 'file'],
        'file.read /etc/orbit/agent' => ['state' => 'present', 'type' => 'directory'],
        'directory.read /etc/orbit/agent' => ['state' => 'present', 'identity' => ['device' => 1, 'inode' => 2]],
        'wireguard.peers.read orbit' => ['peers' => $peers],
        'file.read /etc/wireguard/orbit.conf' => nodeRemoveFile("[Interface]\n"),
        'file.read '.NodeWireGuardHubInput::peerFile($departing->id) => nodeRemoveFile('peer'),
        'file.read '.RouteHostSteps::Records => nodeRemoveFile("host-record=gateway.orbit,10.44.0.9\nhost-record=departing,10.44.0.2\n"),
        'file.read '.RouteHostSteps::Catalog => nodeRemoveFile($catalog),
    ];
}

it('runs every departing step, the keys last, before the Hub cut, and only other-Node work after it', function (): void {
    nodeRemoveReads(nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey));

    $plan = app(RustNodeRemovalPlan::class)->plan($this->departing, nodeRemoveIntent($this->hub), offline: false);
    $names = array_keys($plan['steps']);
    $position = static fn (string $name): int => (int) array_search($name, $names, true);

    expect($names)->toContain('keep-public-ssh', 'stop-footprint-unit-0', 'remove-footprint-0', 'remove-footprint-1', 'reload-departing-units',
        'revoke-key-0', 'revoke-key-1', 'check-footprint-0', 'apply-hub-peers', 'publish-dns', 'read-departing-dns');
    $departing = array_values(array_filter($names, fn (string $name): bool => $plan['steps'][$name]['node'] === $this->departing->id));
    $firstHub = min(array_map($position, array_filter($names, fn (string $name): bool => $plan['steps'][$name]['node'] === $this->hub->id)));
    expect(max(array_map($position, $departing)))->toBeLessThan($firstHub)
        ->and($position('revoke-key-1'))->toBeGreaterThan($position('reload-departing-units'))
        ->and($position('revoke-key-1'))->toBeGreaterThan($position('revoke-key-0'))
        ->and($plan['steps']['revoke-key-0']['input'])->toMatchArray(['key' => 'ssh-ed25519 AAAAgateway gateway', 'state' => 'absent',
            'path' => '/home/orbit/.ssh/authorized_keys'])
        ->and($plan['unaddressable'])->toBe(['orbit:task-vms-dns-tcp'])
        // The before records name the departing Node: it answers before the cut and is gone after the publication.
        ->and($plan['steps']['read-departing-dns']['expect']['rcode'])->toBe('NOERROR')
        ->and($plan['steps'])->not->toHaveKey('verify-departing-dns')
        ->and($plan['steps']['verify-dns-catalog']['expect']['sha256'])->toBe(hash('sha256', "{}\n"))
        ->and($plan['steps']['verify-hub-peers']['expect']['peers'])->not->toHaveKey($this->departingKey);
});

it('plans only the checks for a Hub peer an earlier run already removed', function (): void {
    $live = nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey, peerPresent: false);
    $live['file.read '.NodeWireGuardHubInput::peerFile($this->departing->id)] = ['state' => 'absent'];
    nodeRemoveReads($live);

    $names = array_keys(app(RustNodeRemovalPlan::class)->plan($this->departing, nodeRemoveIntent($this->hub), offline: false)['steps']);

    expect($names)->not->toContain('apply-hub-peers', 'read-hub-peers', 'remove-peer-file', 'ensure-hub-config')
        ->and($names)->toContain('verify-hub-peers', 'verify-peer-file', 'publish-dns');
});

it('plans no departing step for an offline removal and still cuts the Hub and withdraws its DNS', function (): void {
    nodeRemoveReads(nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey));

    $plan = app(RustNodeRemovalPlan::class)->plan($this->departing, nodeRemoveIntent($this->hub), offline: true);

    expect(array_filter($plan['steps'], fn (array $step): bool => $step['node'] === $this->departing->id))->toBe([])
        ->and(array_keys($plan['steps']))->toContain('apply-hub-peers', 'publish-dns');
});

it('refuses with nothing planned when a Node cannot answer a read', function (): void {
    $live = nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey);
    unset($live['wireguard.peers.read orbit']);
    nodeRemoveReads($live);

    expect(fn () => app(RustNodeRemovalPlan::class)->plan($this->departing, nodeRemoveIntent($this->hub), offline: false))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe('node.executor_unavailable'));
});

it('lists only the departing artifacts no earlier run removed', function (): void {
    $operation = Operation::query()->create(['kind' => 'node.remove', 'target_type' => 'node', 'target_id' => $this->departing->id,
        'node_id' => $this->departing->id, 'status' => 'failed', 'input' => [], 'actor' => 'operator']);
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'revoke-key-1', 'node_id' => $this->departing->id,
        'action' => 'ssh.authorized_key.ensure', 'target' => (string) $this->departing->id, 'after' => [], 'status' => 'done', 'sends' => 1,
        'budget_ms' => 60_000, 'resend_ms' => 10_000]);

    expect(RustNodeRemovalPlan::finishedEarlier($this->departing, ['footprint', 'revoke-key-']))->toBe(['revoke-key-']);
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'revoke-key-2', 'node_id' => $this->departing->id,
        'action' => 'ssh.authorized_key.ensure', 'target' => (string) $this->departing->id, 'after' => [], 'status' => 'pending', 'sends' => 0,
        'budget_ms' => 60_000, 'resend_ms' => 10_000]);
    // A category the run left partly done stays listed.
    expect(RustNodeRemovalPlan::finishedEarlier($this->departing, ['footprint', 'revoke-key-']))->toBe([]);
});

it('takes the departing name from the catalog suffixes the Hub serves now, not from the recorded state', function (): void {
    $live = nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey, catalog: json_encode(['suffixes' => ['departing' => '10.44.0.2']]));
    $live['file.read '.RouteHostSteps::Records] = nodeRemoveFile("host-record=gateway.orbit,10.44.0.9\n");
    nodeRemoveReads($live);
    $intent = nodeRemoveIntent($this->hub, ['dns' => [['node_id' => $this->hub->id,
        // A failed earlier removal: the recorded state already leaves the name out.
        'before' => ['records' => "host-record=gateway.orbit,10.44.0.9\n", 'catalog' => json_encode(['suffixes' => []])],
        'after' => ['records' => "host-record=gateway.orbit,10.44.0.9\n", 'catalog' => json_encode(['suffixes' => []])]]]]);

    $plan = app(RustNodeRemovalPlan::class)->plan($this->departing, $intent, offline: false);

    expect($plan['steps']['read-departing-dns']['expect']['rcode'])->toBe('NOERROR')
        ->and($plan['steps'])->not->toHaveKey('verify-departing-dns');
});

it('never queries a departing name the Hub no longer serves, as on a retry after the DNS publication', function (): void {
    $live = nodeRemoveLive($this->departing, $this->hubKey, $this->departingKey, peerPresent: false,
        catalog: json_encode(['suffixes' => []]));
    $live['file.read '.NodeWireGuardHubInput::peerFile($this->departing->id)] = ['state' => 'absent'];
    // An earlier run published the withdrawal: the Hub serves neither a records line nor a suffix for the name.
    $live['file.read '.RouteHostSteps::Records] = nodeRemoveFile("host-record=gateway.orbit,10.44.0.9\n");
    nodeRemoveReads($live);

    $steps = app(RustNodeRemovalPlan::class)->plan($this->departing, nodeRemoveIntent($this->hub), offline: true)['steps'];

    expect($steps)->not->toHaveKey('read-departing-dns')
        ->and($steps)->not->toHaveKey('verify-departing-dns')
        ->and(array_keys($steps))->toContain('read-neighbor-dns', 'publish-dns', 'verify-dns-records', 'verify-dns-catalog');
});
