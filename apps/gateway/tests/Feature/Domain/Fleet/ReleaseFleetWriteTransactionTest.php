<?php

declare(strict_types=1);

use App\Actions\Fleet\ContinueReleaseFleetAction;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Fleet\FleetServingRelease;
use App\Domain\Fleet\ReleaseNodeInputs;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Tools\ActiveToolPolicy;
use App\Domain\Tools\ToolConvergeIntent;
use App\Domain\Tools\ToolManagerName;
use App\Domain\Tools\ToolManagerRegistry;
use App\Domain\Tools\ToolPolicy;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\AgentView\AgentReportedVersions;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Caddy\Build\NodeCaddySiteSource;
use App\Infrastructure\MachineSoftware\ConnServerRelease;
use App\Infrastructure\MachineSoftware\ConnServerReleases;
use App\Infrastructure\Swamp\SwampConnection;
use App\Models\ConnServerNode;
use App\Models\GatewayRelease;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Foundation\Testing\RefreshDatabaseState;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Queue;
use Symfony\Component\Yaml\Yaml;
use Tests\Support\ServingRecipeFixture;
use Tests\Support\SwampNodeFixture;

uses(RefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    $root = sys_get_temp_dir().'/orbit-fleet-write-tx-'.bin2hex(random_bytes(8));
    $this->commit = 'f1ee710c'.str_repeat('0', 32);
    $releasePath = $root.'/releases/'.substr($this->commit, 0, 12);
    ServingRecipeFixture::write($releasePath.'/apps/gateway');
    $database = $root.'/gateway.sqlite3';
    $default = DB::getDefaultConnection();
    $connections = ['fleet-pass', 'unrelated-writer'];
    $this->beforeApplicationDestroyed(static function () use ($root, $connections, $default): void {
        app(SwampConnection::class)->release();
        foreach ($connections as $name) {
            DB::purge($name);
        }
        DB::setDefaultConnection($default);
        RefreshDatabaseState::$migrated = true;
        File::deleteDirectory($root);
    });
    DB::rollBack();
    DB::statement('VACUUM INTO ?', [$database]);
    foreach ($connections as $name) {
        config(["database.connections.{$name}" => [...config("database.connections.{$default}"), 'database' => $database, 'busy_timeout' => 0]]);
    }
    DB::setDefaultConnection('fleet-pass');
    $this->fleet = DB::connection('fleet-pass');
    $this->writer = DB::connection('unrelated-writer');
    expect($this->fleet->getPdo())->not->toBe($this->writer->getPdo())
        ->and($this->fleet->getConfig('transaction_mode'))->toBe('IMMEDIATE');

    file_put_contents($releasePath.'/REVISION', $this->commit."\n");
    symlink('releases/'.substr($this->commit, 0, 12), $root.'/orbit');
    $manifestPath = $root.'/agent.json';
    file_put_contents($manifestPath, json_encode(['commit' => $this->commit, 'version' => '1.2.3',
        'artifacts' => ['linux-x86_64' => ['sha256' => str_repeat('b', 64), 'url' => 'https://artifacts.example/agent']]], JSON_THROW_ON_ERROR));

    $this->frames = [];
    $socket = Mockery::mock(WebSocketClient::class);
    $socket->shouldReceive('connect', 'close')->andReturnNull();
    $socket->shouldReceive('isConnected')->andReturnTrue();
    $socket->shouldReceive('send')->andReturnUsing(function (array $frame): void {
        $this->frames[] = $frame;
    });
    $socket->shouldReceive('receive')->andReturnUsing(function (): array {
        $frame = end($this->frames);
        if ($frame['type'] === 'vault.put') {
            return [['type' => 'vault.put', 'id' => $frame['id'], 'payload' => ['data' => ['vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
        }

        return [['type' => 'event', 'id' => $frame['id'], 'event' => ['kind' => 'started', 'workflowName' => 'operation-node-converge', 'runId' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844']]];
    });
    app()->instance(WebSocketClient::class, $socket);
    $this->mock(LeafCertificateSigner::class, fn ($mock) => $mock->shouldReceive('rootCertificate')->andReturn("-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n"));

    config([
        'cache.default' => 'array',
        'fleet.rollout' => true,
        'app.version' => $this->commit,
        'orbit.home' => $root.'/home',
        'orbit.gateway_checkout' => $root.'/orbit/apps/gateway',
        'orbit.agent.delivery' => $manifestPath,
        'instances.fleet_marker' => '/fixture/no-nested-fleet',
        'swamp.run_token' => 'test-token',
        'swamp.read_token' => 'read-token',
        'swamp.address' => 'swamp.test',
        'swamp.ca_path' => '/test/ca.pem',
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    app()->instance(FleetServingRelease::class, new FleetServingRelease($releasePath.'/apps/gateway'));
    app()->instance(AgentDelivery::class, new AgentDelivery($manifestPath, '/unused'));
    $this->root = $root;
    $this->manifestPath = $manifestPath;
});

/**
 * Sets up a serving Gateway, an active Linux workload Node with an enrolled apt Tool ready for a full converge,
 * an unrelated Node that a concurrent SQLite connection writes to, and a pending verified release.
 *
 * @return array{release: GatewayRelease, target: Node, unrelated: Node, catalog: string}
 */
function fleetWriteFixture(): array
{
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => LifecycleStatus::Active]);
    app(GatewayServingHost::class)->remember($gateway);

    $target = Node::withoutEvents(static function (): Node {
        $node = Node::query()->create(['name' => 'workload', 'public_ssh_host' => '192.0.2.31',
            'user' => 'orbit', 'wireguard_ip' => '10.44.0.31', 'ssh_host_fingerprint' => 'SHA256:workload',
            'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'pinned-workload',
            'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']);
        $node->forceFill(['agent_secret_hash' => hash('sha256', 'workload-agent-secret')])->save();

        return $node;
    });
    $target->roles()->create(['role' => RoleName::Database, 'status' => LifecycleStatus::Active]);

    $aptManager = ToolManagerRecord::query()->firstOrCreate(
        ['node_id' => $target->id, 'name' => ToolManagerName::Apt->value],
        ['status' => LifecycleStatus::Active],
    );
    Tool::query()->create(['node_id' => $target->id, 'tool_manager_id' => $aptManager->id,
        'package' => 'ripgrep', 'desired_version' => '14.1.0-1', 'status' => ToolStatus::Installed, 'owned' => true]);

    $catalogPath = test()->root.'/tools.yaml';
    file_put_contents($catalogPath, Yaml::dump([
        'schema' => 1,
        'packages' => [['manager' => 'apt', 'package' => 'ripgrep', 'version' => '14.1.0-1']],
    ], 4));
    DB::table('tool_policy')->updateOrInsert(['id' => 1], ['mode' => 'file', 'catalog_path' => $catalogPath]);

    $unrelated = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'unrelated', 'public_ssh_host' => '192.0.2.32',
        'user' => 'orbit', 'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']));

    $delivery = app(AgentDelivery::class);
    $inputs = app(ReleaseNodeInputs::class);
    foreach ([$gateway, $target] as $node) {
        $node->forceFill(['release_inputs' => [
            'host' => $inputs->host(node: $node),
            'agent' => $delivery->pin($node),
            'roles' => $node->id === $target->id ? [] : array_map(static fn (array $role): string => $role['digest'], $inputs->roles($node)),
        ]])->saveQuietly();
    }

    $release = GatewayRelease::query()->create(['sha' => test()->commit, 'trigger' => 'auto', 'outcome' => 'verified',
        'duration_ms' => 0, 'phases' => ['fleet' => ['status' => 'pending', 'nodes' => []]]]);

    return ['release' => $release, 'target' => $target, 'unrelated' => $unrelated, 'catalog' => $catalogPath];
}

it('runs non-database reads outside the SQLite write transaction, lets concurrent writers commit, and logs held_ms', function (): void {
    ['release' => $release, 'target' => $target, 'unrelated' => $unrelated] = fleetWriteFixture();
    $writer = $this->writer;
    $observations = new ArrayObject;

    $assertOutsideWriter = static function (string $label) use ($writer, $observations, $unrelated): void {
        $level = DB::transactionLevel();
        $observations->append([$label, $level]);
        expect($level)->toBe(0, "{$label} ran while a SQLite transaction was open (level {$level}).");
        // With busy_timeout=0, this fails immediately with "database is locked" if the fleet pass holds the writer.
        $writer->transaction(static fn () => $writer->table('nodes')->where('id', $unrelated->id)->update(['tld' => $label.'.test']));
    };

    $realPolicy = app(ToolPolicy::class);
    app()->instance(ToolPolicy::class, new readonly class($realPolicy, $assertOutsideWriter) extends ToolPolicy
    {
        public function __construct(private ToolPolicy $inner, private Closure $probe)
        {
            parent::__construct(app(ToolManagerRegistry::class));
        }

        public function active(): ActiveToolPolicy
        {
            ($this->probe)('tool_policy');

            return $this->inner->active();
        }
    });

    $realConnReleases = app(ConnServerReleases::class);
    app()->instance(ConnServerReleases::class, new class($realConnReleases, $assertOutsideWriter) extends ConnServerReleases
    {
        public function __construct(private ConnServerReleases $inner, private Closure $probe) {}

        public function find(?string $version): ?ConnServerRelease
        {
            ($this->probe)('conn_server_releases');

            return $this->inner->find($version);
        }
    });

    app()->instance(AgentDelivery::class, new class($this->manifestPath, $assertOutsideWriter) extends AgentDelivery
    {
        private bool $probed = false;

        public function __construct(string $manifestPath, private Closure $probe)
        {
            parent::__construct($manifestPath, '/unused');
        }

        public function artifacts(): array
        {
            if (! $this->probed) {
                $this->probed = true;
                ($this->probe)('agent_delivery');
            }

            return parent::artifacts();
        }
    });

    $realReported = app(AgentReportedVersions::class);
    app()->instance(AgentReportedVersions::class, new readonly class($realReported, $assertOutsideWriter) extends AgentReportedVersions
    {
        public function __construct(private AgentReportedVersions $inner, private Closure $probe)
        {
            parent::__construct(Cache::store('array'));
        }

        public function get(int $nodeId): ?array
        {
            ($this->probe)('agent_reported_versions');

            return $this->inner->get($nodeId);
        }
    });

    Log::spy();

    $delay = app(ContinueReleaseFleetAction::class)->execute($release);

    expect($delay)->toBe(10)
        ->and(array_unique(array_column($observations->getArrayCopy(), 0)))->toContain('tool_policy', 'conn_server_releases', 'agent_delivery', 'agent_reported_versions')
        ->and(array_unique(array_column($observations->getArrayCopy(), 1)))->toBe([0])
        ->and($unrelated->refresh()->tld)->toBe('agent_reported_versions.test');

    $converge = Operation::query()->where('kind', 'node.converge')->sole();
    expect($converge->node_id)->toBe($target->id)
        ->and(array_column($converge->input['_converge']['intent']['tools'], 'package'))->toBe(['ripgrep']);

    Log::shouldHaveReceived('info')->withArgs(static fn (string $message, array $context): bool => $message === 'Release fleet pass ran.'
        && $context['release_id'] === $release->id
        && $context['outcome'] === 'committed'
        && $context['delay'] === 10
        && is_float($context['held_ms'])
        && $context['held_ms'] >= 0.0
        && $context['held_ms'] < 1000.0)->once();
});

it('rechecks tool policy under the writer and defers without admitting when mode or catalog path changes after preflight', function (): void {
    ['release' => $release, 'catalog' => $catalogPath] = fleetWriteFixture();
    $secondCatalog = $this->root.'/tools-next.yaml';
    file_put_contents($secondCatalog, Yaml::dump([
        'schema' => 1,
        'packages' => [['manager' => 'apt', 'package' => 'ripgrep', 'version' => '14.1.1-1']],
    ], 4));

    $writer = $this->writer;
    $switched = new ArrayObject;
    $realPolicy = app(ToolPolicy::class);
    app()->instance(ToolPolicy::class, new readonly class($realPolicy, $writer, $secondCatalog, $switched) extends ToolPolicy
    {
        /** @param ArrayObject<int, bool> $switched */
        public function __construct(private ToolPolicy $inner, private mixed $writer, private string $nextCatalog, private ArrayObject $switched)
        {
            parent::__construct(app(ToolManagerRegistry::class));
        }

        public function active(): ActiveToolPolicy
        {
            $active = $this->inner->active();
            if ($this->switched->count() === 0) {
                $this->switched->append(true);
                $this->writer->transaction(fn () => $this->writer->table('tool_policy')->where('id', 1)->update(['catalog_path' => $this->nextCatalog]));
            }

            return $active;
        }
    });

    $action = app(ContinueReleaseFleetAction::class);
    expect($action->execute($release))->toBe(10)
        ->and($switched->count())->toBe(1)
        ->and(Operation::query()->count())->toBe(0);

    // The next pass reads the updated catalog before taking the writer and commits its coordinate.
    expect($action->execute($release))->toBe(10);
    $converge = Operation::query()->where('kind', 'node.converge')->sole();
    expect($converge->input['_converge']['intent']['tools'][0]['desired_version'])->toBe('14.1.1-1')
        ->and($catalogPath)->not->toBe($secondCatalog);
});

it('uses indexed SQLite query plans on operations during release pass converge admission and detects locked terminal writers', function (): void {
    ['release' => $release, 'target' => $target] = fleetWriteFixture();

    // Seed an active canary so ConnServerRollout::releaseGate() exercises its ConnServer writer check too.
    $canary = Node::withoutEvents(static fn (): Node => Node::query()->create(['name' => 'canary', 'public_ssh_host' => '192.0.2.33',
        'user' => 'orbit', 'wireguard_ip' => '10.44.0.33', 'ssh_host_fingerprint' => 'SHA256:canary',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'pinned-canary',
        'status' => LifecycleStatus::Active, 'platform' => 'macos', 'architecture' => 'arm64']));
    $connManager = ToolManagerRecord::query()->firstOrCreate(
        ['node_id' => $canary->id, 'name' => ToolManagerName::ConnServer->value],
        ['status' => LifecycleStatus::Active],
    );
    $connTool = Tool::query()->create(['node_id' => $canary->id, 'tool_manager_id' => $connManager->id,
        'package' => 'conn-server', 'desired_version' => '0.5.2', 'status' => ToolStatus::Installed, 'owned' => true]);
    ConnServerNode::query()->create(['node_id' => $canary->id, 'platform' => 'mac', 'path' => '~/Applications/Conn Server.app',
        'service' => 'com.nckrtl.conn-server', 'port' => 3773, 'user' => 'orbit', 'canary' => true, 'tool_withdrawn' => false]);
    expect($connTool->exists)->toBeTrue();

    $plans = [];
    $connection = $this->fleet;
    $connection->listen(static function (QueryExecuted $query) use (&$plans, $connection): void {
        if ($connection->transactionLevel() === 0 || ! preg_match('/\A\s*select\b/i', $query->sql) || ! str_contains($query->sql, '"operations"')) {
            return;
        }
        $rows = $connection->select('EXPLAIN QUERY PLAN '.$query->sql, $query->bindings);
        $plans[] = [
            'sql' => $query->sql,
            'details' => array_map(static fn (object $row): string => (string) ($row->detail ?? ''), $rows),
        ];
    });

    expect(app(ContinueReleaseFleetAction::class)->execute($release))->toBe(10);
    expect($plans)->not->toBeEmpty();

    foreach ($plans as $entry) {
        foreach ($entry['details'] as $detail) {
            expect($detail)->not->toContain('SCAN operations', 'Full table scan inside fleet write transaction: '.$entry['sql'])
                ->and($detail)->not->toContain('operations_kind_node_id_status_created_at_index (kind=?)', 'Wide kind-only scan inside fleet write transaction: '.$entry['sql']);
        }
    }

    // Verify the split indexed writer check still catches both open-status and locked-terminal tool writers.
    $converge = Operation::query()->where('kind', 'node.converge')->sole();
    expect(ToolConvergeIntent::hasWriters())->toBeTrue()
        ->and(ToolConvergeIntent::writers()->pluck('id')->all())->toContain($converge->id);

    $converge->update(['status' => OperationStatus::Failed, 'lock_key' => 'node:'.$target->id]);
    expect(ToolConvergeIntent::hasWriters())->toBeTrue()
        ->and(ToolConvergeIntent::writers()->pluck('id')->all())->toContain($converge->id);

    $converge->update(['lock_key' => null]);
    expect(ToolConvergeIntent::hasWriters())->toBeFalse()
        ->and(ToolConvergeIntent::writers()->all())->toBe([]);
});

it('skips discarded role publications, metrics fleet exporters, and Caddyfile renders during node.converge capture', function (): void {
    ['release' => $release, 'target' => $target] = fleetWriteFixture();
    $target->roles()->create(['role' => RoleName::AppDev, 'status' => LifecycleStatus::Active]);

    $metrics = Node::withoutEvents(static function (): Node {
        $node = Node::query()->create(['name' => 'metrics', 'public_ssh_host' => '192.0.2.34',
            'user' => 'orbit', 'wireguard_ip' => '10.44.0.34', 'ssh_host_fingerprint' => 'SHA256:metrics',
            'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'pinned-metrics',
            'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64']);
        $node->forceFill(['agent_secret_hash' => hash('sha256', 'metrics-agent-secret')])->save();

        return $node;
    });
    $metrics->roles()->create(['role' => RoleName::Metrics, 'status' => LifecycleStatus::Active]);
    $inputs = app(ReleaseNodeInputs::class);
    $metrics->forceFill(['release_inputs' => [
        'host' => $inputs->host(node: $metrics),
        'agent' => app(AgentDelivery::class)->pin($metrics),
        'roles' => array_map(static fn (array $role): string => $role['digest'], $inputs->roles($metrics)),
    ]])->saveQuietly();

    $caddyRenderCalls = new ArrayObject;
    app()->instance(NodeCaddyfileRenderer::class, new NodeCaddyfileRenderer([
        new readonly class($caddyRenderCalls) implements NodeCaddySiteSource
        {
            /** @param ArrayObject<int, int> $calls */
            public function __construct(private ArrayObject $calls) {}

            public function order(): int
            {
                return 0;
            }

            public function sites(Node $node): array
            {
                $this->calls->append($node->id);

                return [];
            }
        },
    ]));

    expect(app(ContinueReleaseFleetAction::class)->execute($release))->toBe(10);

    $converge = Operation::query()->where('kind', 'node.converge')->sole();
    expect($converge->node_id)->toBe($target->id)
        ->and($caddyRenderCalls->count())->toBe(0)
        ->and(array_column($converge->input['_converge']['intent']['roles'], 'role'))->toBe(['database', 'app-dev'])
        ->and(array_column($converge->input['_converge']['intent']['roles'], 'publications'))->toBe([[], []])
        ->and(array_column($converge->input['_converge']['intent']['roles'], 'exporters'))->toBe([[], []])
        ->and(array_column($converge->input['_converge']['intent']['roles'], 'prometheus'))->toBe([null, null]);
});
