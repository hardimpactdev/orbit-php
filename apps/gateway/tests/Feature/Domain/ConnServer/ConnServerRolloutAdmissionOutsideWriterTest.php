<?php

declare(strict_types=1);

use App\Domain\ConnServer\ConnServerRollout;
use App\Domain\ConnServer\ConnServerToolManager;
use App\Domain\Engine\MachineBus;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ToolManagerName;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\ConnServerNode;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\MigratedDatabaseCopy;
use Tests\Support\SwampNodeFixture;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Queue::fake();
    $database = TestOrbitHome::scratch('conn-server-rollout-outside-writer-'.bin2hex(random_bytes(4)).'.sqlite');
    File::ensureDirectoryExists(dirname($database));
    MigratedDatabaseCopy::write($database);
    config([
        'database.connections.sqlite.database' => $database,
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.rust_receipt_plans' => [ConnServerRollout::Kind],
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    DB::purge('sqlite');
    DB::reconnect('sqlite');
    $this->database = $database;
    $this->store = stat($database);
    expect(DB::transactionLevel())->toBe(0);

    SwampNodeFixture::ensure();
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'linux-conn', 'public_ssh_host' => '192.0.2.80', 'wireguard_ip' => '10.44.0.80', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:conn', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'conn-key',
        'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64',
    ]));
    config(['orbit.rust_conn_server_rollout_nodes' => [(string) $this->node->id]]);
    $manager = ToolManagerRecord::query()->create([
        'node_id' => $this->node->id, 'name' => ToolManagerName::ConnServer->value, 'status' => LifecycleStatus::Active,
    ]);
    $this->tool = Tool::query()->create([
        'node_id' => $this->node->id, 'tool_manager_id' => $manager->id, 'package' => ConnServerToolManager::Package,
        'desired_version' => '0.5.1', 'installed_version' => '0.5.1', 'status' => ToolStatus::Installed, 'owned' => true,
    ]);
    $this->server = ConnServerNode::query()->create([
        'node_id' => $this->node->id, 'platform' => 'linux', 'path' => '/opt/conn-server/current',
        'service' => 'conn-server.service', 'port' => 3773, 'user' => 'orbit', 'canary' => true,
        'notify_before_restart' => false, 'tool_withdrawn' => false,
    ]);
});

function connRolloutConcurrentWrite(string $database, ?Closure $write = null): void
{
    $pdo = new PDO('sqlite:'.$database);
    $pdo->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
    $pdo->exec('PRAGMA busy_timeout = 100');
    $pdo->exec('BEGIN IMMEDIATE');
    try {
        if ($write !== null) {
            $write($pdo);
        }
        $pdo->exec('COMMIT');
    } catch (Throwable $exception) {
        $pdo->exec('ROLLBACK');
        throw $exception;
    }
}

/**
 * @param  list<array{0: string, 1: int, 2: bool}>  $observed
 */
function bindConnRolloutNetworkFakes(string $database, array $store, array &$observed, ?Closure $duringCapabilityRead = null): void
{
    $actions = [
        'archive.member.read',
        'file.delete_if_digest',
        'file.download.ensure',
        'file.ensure',
        'file.read',
        'http.probe',
        'systemd.unit.exec_start.read',
    ];
    $features = ['file.download.ensure_expected_digest', 'http.probe.body', 'http.probe.expect'];

    Http::fake([
        '*/engine/local-plans' => static function () use ($database, $store, &$observed) {
            $level = DB::transactionLevel();
            $inTransaction = DB::getPdo()->inTransaction();
            $observed[] = ['http:local-plans', $level, $inTransaction];
            expect($level)->toBe(0, "http:local-plans ran while DB::transactionLevel() was {$level}")
                ->and($inTransaction)->toBeFalse('http:local-plans ran inside a PDO transaction');
            connRolloutConcurrentWrite($database);

            return Http::response([
                'plans' => [ConnServerRollout::Kind.'.r1'],
                'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
            ]);
        },
    ]);

    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturnUsing(static function () use ($database, $actions, $features, &$observed, $duringCapabilityRead): Payload {
        $level = DB::transactionLevel();
        $inTransaction = DB::getPdo()->inTransaction();
        $observed[] = ['nats:capabilities', $level, $inTransaction];
        expect($level)->toBe(0, "nats:capabilities ran while DB::transactionLevel() was {$level}")
            ->and($inTransaction)->toBeFalse('nats:capabilities ran inside a PDO transaction');
        connRolloutConcurrentWrite($database, $duringCapabilityRead);

        return new Payload(json_encode([
            'actions' => $actions,
            'node_targets' => $actions,
            'features' => $features,
        ], JSON_THROW_ON_ERROR));
    });
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
    test()->mock(MachineBus::class)->shouldReceive('publishStart');
}

it('performs RustConnServerRollout capability checks outside DB::transaction and binds the Rust plan', function (): void {
    $observed = [];
    bindConnRolloutNetworkFakes($this->database, $this->store, $observed);

    $operation = app(ConnServerRollout::class)->admit(
        dryRun: true,
        scope: 'nodes',
        nodeIds: [$this->node->id],
        triggeredBy: 'operator',
        requestId: 'req-rollout-1',
    );

    expect($operation->kind)->toBe(ConnServerRollout::Kind)
        ->and(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and(array_column($observed, 0))->toBe(['http:local-plans', 'nats:capabilities']);
});

it('refuses ConnServerRollout::admit with conn_server.release_conflict when a selected server changes during capability checks', function (): void {
    $observed = [];
    bindConnRolloutNetworkFakes($this->database, $this->store, $observed, function (PDO $pdo): void {
        $stmt = $pdo->prepare('UPDATE conn_server_nodes SET port = ? WHERE id = ?');
        $stmt->execute([3774, $this->server->id]);
    });

    expect(fn () => app(ConnServerRollout::class)->admit(
        dryRun: true,
        scope: 'nodes',
        nodeIds: [$this->node->id],
        triggeredBy: 'operator',
        requestId: 'req-rollout-stale-server',
    ))->toThrow(static function (ResourceOperationException $error): void {
        expect($error->errorCode)->toBe('conn_server.release_conflict')
            ->and($error->status)->toBe(409);
    });
    expect(Operation::query()->count())->toBe(0);
});

it('refuses ConnServerRollout::admit with conn_server.pin_changed when the desired release pin changes during capability checks', function (): void {
    $observed = [];
    bindConnRolloutNetworkFakes($this->database, $this->store, $observed, function (PDO $pdo): void {
        $stmt = $pdo->prepare('UPDATE tools SET desired_version = ? WHERE id = ?');
        $stmt->execute(['0.5.2', $this->tool->id]);
    });

    expect(fn () => app(ConnServerRollout::class)->admit(
        dryRun: true,
        scope: 'nodes',
        nodeIds: [$this->node->id],
        triggeredBy: 'operator',
        requestId: 'req-rollout-stale-pin',
    ))->toThrow(static function (ResourceOperationException $error): void {
        expect($error->errorCode)->toBe('conn_server.pin_changed')
            ->and($error->status)->toBe(409);
    });
    expect(Operation::query()->count())->toBe(0);
});

it('refuses ConnServerRollout::admit with operation.target_busy when another rollout takes the lock during capability checks', function (): void {
    $observed = [];
    bindConnRolloutNetworkFakes($this->database, $this->store, $observed, static function (PDO $pdo): void {
        $stmt = $pdo->prepare('INSERT INTO operations (kind, target_type, target_id, node_id, input, status, lock_key, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)');
        $stmt->execute([ConnServerRollout::Kind, 'fleet', SwampNode::id(), SwampNode::id(), '{}', 'queued', ConnServerRollout::Kind, '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
    });

    expect(fn () => app(ConnServerRollout::class)->admit(
        dryRun: true,
        scope: 'nodes',
        nodeIds: [$this->node->id],
        triggeredBy: 'operator',
        requestId: 'req-rollout-busy',
    ))->toThrow(static function (ResourceOperationException $error): void {
        expect($error->errorCode)->toBe('operation.target_busy')
            ->and($error->status)->toBe(409);
    });
    expect(Operation::query()->count())->toBe(1);
});

it('replays a racing identical Idempotency-Key committed during ConnServerRollout capability checks', function (): void {
    $observed = [];
    $committedId = null;
    bindConnRolloutNetworkFakes($this->database, $this->store, $observed, static function (PDO $pdo) use (&$committedId): void {
        $stmt = $pdo->prepare('INSERT INTO operations (kind, target_type, target_id, node_id, input, status, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)');
        $stmt->execute([ConnServerRollout::Kind, 'fleet', SwampNode::id(), SwampNode::id(), '{}', 'queued', 'rollout-race-1', 'fp-rollout-1', ConnServerRollout::Kind, '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
        $committedId = (int) $pdo->lastInsertId();
    });

    $operation = app(OperationIdempotency::class)->under(
        ConnServerRollout::Kind,
        'rollout-race-1',
        'fp-rollout-1',
        fn (): Operation => app(ConnServerRollout::class)->admit(
            dryRun: true,
            scope: 'nodes',
            nodeIds: [$this->node->id],
            triggeredBy: 'operator',
            requestId: 'req-rollout-replay',
        ),
    );

    expect($operation->id)->toBe($committedId)
        ->and(Operation::query()->count())->toBe(1);
});
