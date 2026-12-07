<?php

declare(strict_types=1);

use App\Actions\Tools\AddAptRepositoryAction;
use App\Actions\Tools\RemoveAptRepositoryAction;
use App\Actions\Tools\StartToolConvergeAction;
use App\Actions\Tools\StartToolOperationAction;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ToolOperationException;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\AptRepository;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request as HttpRequest;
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
    $database = TestOrbitHome::scratch('tool-admission-outside-writer-'.bin2hex(random_bytes(4)).'.sqlite');
    File::ensureDirectoryExists(dirname($database));
    MigratedDatabaseCopy::write($database);
    config([
        'database.connections.sqlite.database' => $database,
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.rust_receipt_plans' => [
            'tool.install',
            'tool.update',
            'tool.remove',
            'tool.converge',
            'tool.release',
            'tool.apt_repository_add',
            'tool.apt_repository_remove',
        ],
        'orbit.rust_tool_key_hosts' => ['packages.example.test'],
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())),
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    DB::purge('sqlite');
    DB::reconnect('sqlite');
    $this->database = $database;
    $this->store = stat($database);
    expect(DB::transactionLevel())->toBe(0);

    SwampNodeFixture::ensure();
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'agent', 'public_ssh_host' => '192.0.2.70', 'wireguard_ip' => '10.44.0.70', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:agent', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'agent-key',
        'status' => LifecycleStatus::Active, 'platform' => 'linux', 'architecture' => 'x86_64',
    ]));
    $this->apt = ToolManagerRecord::query()->create(['node_id' => $this->node->id, 'name' => 'apt', 'status' => LifecycleStatus::Active]);
});

/** Runs an independent SQLite BEGIN IMMEDIATE write transaction against the same file while a network call is in flight. */
function concurrentSqliteWrite(string $database, ?Closure $write = null): void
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

function assertOutsideWriteTransaction(string $database, array &$observed, string $label, ?Closure $concurrent = null): void
{
    $level = DB::transactionLevel();
    $inTransaction = DB::getPdo()->inTransaction();
    $observed[] = [$label, $level, $inTransaction];
    expect($level)->toBe(0, "{$label} ran while DB::transactionLevel() was {$level}")
        ->and($inTransaction)->toBeFalse("{$label} ran inside a PDO transaction");
    concurrentSqliteWrite($database, $concurrent);
}

/**
 * Configures fake local-plans HTTP + EngineBus NATS capability dispatch + NodeReadBus signed reads, asserting that every
 * network call runs with DB::transactionLevel() === 0 and without holding SQLite's writer lock.
 *
 * @param  list<string>  $plans
 * @param  list<string>  $actions
 * @param  list<string>  $features
 * @param  Closure(int, list<SignedExecutorOrder>): list<array<string, mixed>>  $onReadAll
 * @param  array<string, Closure(HttpRequest): mixed>  $extraHttp
 */
function bindOutsideWriterNetworkFakes(
    string $database,
    array $store,
    array $plans,
    array $actions,
    array $features,
    Closure $onReadAll,
    array &$observed,
    array $extraHttp = [],
): void {
    Http::fake([
        '*/engine/local-plans' => static function () use ($database, $store, $plans, &$observed) {
            assertOutsideWriteTransaction($database, $observed, 'http:local-plans');

            return Http::response([
                'plans' => $plans,
                'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
            ]);
        },
        ...$extraHttp,
    ]);

    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturnUsing(static function () use ($database, $actions, $features, &$observed): Payload {
        assertOutsideWriteTransaction($database, $observed, 'nats:capabilities');

        return new Payload(json_encode([
            'actions' => $actions,
            'node_targets' => $actions,
            'features' => $features,
        ], JSON_THROW_ON_ERROR));
    });
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));

    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(
        static function (int $node, array $orders) use ($database, $onReadAll, &$observed): array {
            assertOutsideWriteTransaction($database, $observed, 'nats:readAll');

            return $onReadAll($node, $orders);
        },
    );
    test()->mock(MachineBus::class)->shouldReceive('publishStart');
}

function signedReply(int $node, object $order, string $action, array $value): array
{
    return [
        'status' => 'output',
        'action' => $action,
        'target' => (string) $node,
        'operation' => $order->operation,
        'stdout' => json_encode($value, JSON_THROW_ON_ERROR),
    ];
}

it('performs RustAptToolAdmission::direct NATS and HTTP reads outside DB::transaction for install, update and remove', function (string $verb): void {
    $observed = [];
    $tool = null;
    if ($verb !== 'install') {
        $tool = Tool::query()->create([
            'node_id' => $this->node->id, 'tool_manager_id' => $this->apt->id, 'package' => 'tree',
            'desired_version' => '1.0', 'installed_version' => '1.0', 'status' => ToolStatus::Installed, 'owned' => true,
        ]);
    }

    $call = 0;
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.'.$verb.'.r1'],
        ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply'],
        [],
        static function (int $node, array $orders) use ($verb, &$call): array {
            $call++;
            if ($call === 1) {
                $prior = $verb === 'install'
                    ? ['present' => false, 'coordinate' => null, 'held' => false]
                    : ['present' => true, 'coordinate' => '1.0', 'held' => false];

                return [
                    signedReply($node, $orders[0], 'apt.manager_version', ['version' => '2.8.0']),
                    signedReply($node, $orders[1], 'package.read', $prior),
                ];
            }
            $plan = $verb === 'remove'
                ? ['candidate' => null, 'install' => [], 'remove' => ['tree']]
                : ['candidate' => '1.0', 'install' => [['package' => 'tree', 'version' => '1.0']], 'remove' => []];

            return [signedReply($node, $orders[0], 'apt.plan', $plan)];
        },
        $observed,
    );

    $operation = app(StartToolOperationAction::class)->execute(
        $verb,
        $this->node->id,
        'apt',
        'tree',
        null,
        $tool,
        version: $verb === 'remove' ? null : '1.0',
    );

    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and(array_column($observed, 0))->toContain('http:local-plans', 'nats:capabilities', 'nats:readAll');
})->with(['install', 'update', 'remove']);

it('performs RustReleaseAdmission::qualify NATS and HTTPS archive reads outside DB::transaction and refuses concurrent Tool creation', function (bool $createDuringDownload): void {
    $archive = gzencode('fake-release-binary');
    expect($archive)->toBeString();
    $pin = app(CurrentRecipe::class)->currentRecipe()->instances->agent['antigravity'];
    $scratch = TestOrbitHome::scratch('release-recipe-'.bin2hex(random_bytes(4)));
    $sourceCore = base_path('resources/machine-software/core.yaml');
    $targetCore = $scratch.'/release/apps/gateway/resources/machine-software/core.yaml';
    File::ensureDirectoryExists(dirname($targetCore));
    File::put($targetCore, str_replace($pin->artifact->digest, hash('sha256', $archive), File::get($sourceCore)));
    symlink($scratch.'/release', $scratch.'/current');
    config(['orbit.gateway_checkout' => $scratch.'/current/apps/gateway']);

    $observed = [];
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.release.r1'],
        ['file.read', 'file.create_if_absent', 'archive.unpack', 'symlink.publish_if_absent', 'file.delete_if_digest', 'file.ensure'],
        ['file.read_entries'],
        static fn (int $node, array $orders): array => [
            signedReply($node, $orders[0], 'file.read', ['state' => 'present', 'type' => 'directory', 'uid' => 0, 'mode' => '0755']),
            signedReply($node, $orders[1], 'file.read', ['state' => 'present', 'type' => 'directory', 'uid' => 0, 'mode' => '0755']),
            signedReply($node, $orders[2], 'file.read', ['state' => 'absent']),
        ],
        $observed,
        extraHttp: [
            $pin->artifact->location => function () use ($archive, $createDuringDownload, &$observed) {
                assertOutsideWriteTransaction($this->database, $observed, 'http:release-archive', $createDuringDownload ? function (PDO $pdo): void {
                    $stmt = $pdo->prepare('INSERT INTO tool_managers (node_id, name, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?)');
                    $stmt->execute([$this->node->id, 'release', 'active', '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
                    $managerId = (int) $pdo->lastInsertId();
                    $toolStmt = $pdo->prepare('INSERT INTO tools (node_id, tool_manager_id, package, status, owned, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)');
                    $toolStmt->execute([$this->node->id, $managerId, 'antigravity', 'installed', 1, '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
                } : null);

                return Http::response($archive, 200);
            },
        ],
    );

    if ($createDuringDownload) {
        expect(fn () => app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null))
            ->toThrow(static function (ToolOperationException $error): void {
                expect($error->errorCode)->toBe('tool.state_invalid')
                    ->and($error->status)->toBe(409);
            });
        expect(Operation::query()->count())->toBe(0);

        return;
    }

    $operation = app(StartToolOperationAction::class)->execute('install', $this->node->id, 'release', 'antigravity', null);

    expect($operation->kind)->toBe('tool.release')
        ->and(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and(array_column($observed, 0))->toContain('http:local-plans', 'nats:capabilities', 'nats:readAll', 'http:release-archive');
})->with(['fresh' => false, 'concurrent creation' => true]);

it('refuses StartToolOperationAction when a concurrent writer changes the Tool row during the NATS read', function (): void {
    $tool = Tool::query()->create([
        'node_id' => $this->node->id, 'tool_manager_id' => $this->apt->id, 'package' => 'tree',
        'desired_version' => '1.0', 'installed_version' => '1.0', 'status' => ToolStatus::Installed, 'owned' => true,
    ]);
    $observed = [];
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.update.r1'],
        ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply'],
        [],
        function (int $node, array $orders) use ($tool): array {
            concurrentSqliteWrite($this->database, static function (PDO $pdo) use ($tool): void {
                $stmt = $pdo->prepare('UPDATE tools SET installed_version = ?, desired_version = ? WHERE id = ?');
                $stmt->execute(['1.1', '1.1', $tool->id]);
            });

            return [
                signedReply($node, $orders[0], 'apt.manager_version', ['version' => '2.8.0']),
                signedReply($node, $orders[1], 'package.read', ['present' => true, 'coordinate' => '1.0', 'held' => false]),
            ];
        },
        $observed,
    );

    expect(fn () => app(StartToolOperationAction::class)->execute('update', $this->node->id, 'apt', 'tree', null, $tool, version: '1.0'))
        ->toThrow(static function (ToolOperationException $error): void {
            expect($error->errorCode)->toBe('tool.state_invalid')
                ->and($error->status)->toBe(409);
        });
    expect(Operation::query()->count())->toBe(0);
});

it('refuses StartToolOperationAction with operation.target_busy when a concurrent writer takes the scope lock during the NATS read', function (): void {
    $observed = [];
    $call = 0;
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.install.r1'],
        ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply'],
        [],
        function (int $node, array $orders) use (&$call): array {
            $call++;
            if ($call === 1) {
                concurrentSqliteWrite($this->database, function (PDO $pdo): void {
                    $stmt = $pdo->prepare('INSERT INTO operations (kind, target_type, target_id, node_id, input, status, lock_key, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)');
                    $stmt->execute(['tool.install', 'node_tools', $this->node->id, $this->node->id, '{"manager":"apt"}', 'queued', "node_tools:{$this->node->id}:apt", '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
                });

                return [
                    signedReply($node, $orders[0], 'apt.manager_version', ['version' => '2.8.0']),
                    signedReply($node, $orders[1], 'package.read', ['present' => false, 'coordinate' => null, 'held' => false]),
                ];
            }

            return [signedReply($node, $orders[0], 'apt.plan', ['candidate' => '1.0', 'install' => [['package' => 'tree', 'version' => '1.0']], 'remove' => []])];
        },
        $observed,
    );

    expect(fn () => app(StartToolOperationAction::class)->execute('install', $this->node->id, 'apt', 'tree', null, version: '1.0'))
        ->toThrow(static function (ResourceOperationException $error): void {
            expect($error->errorCode)->toBe('operation.target_busy')
                ->and($error->status)->toBe(409);
        });
    expect(Operation::query()->count())->toBe(1);
});

it('replays a racing identical Idempotency-Key committed during the pre-transaction NATS read', function (): void {
    $observed = [];
    $call = 0;
    $committedId = null;
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.install.r1'],
        ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply'],
        [],
        function (int $node, array $orders) use (&$call, &$committedId): array {
            $call++;
            if ($call === 1) {
                concurrentSqliteWrite($this->database, function (PDO $pdo) use (&$committedId): void {
                    $stmt = $pdo->prepare('INSERT INTO operations (kind, target_type, target_id, node_id, input, status, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)');
                    $stmt->execute(['tool.install', 'node_tools', $this->node->id, $this->node->id, '{"manager":"apt"}', 'queued', 'race-key-1', 'fp-1', "node_tools:{$this->node->id}:apt", '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
                    $committedId = (int) $pdo->lastInsertId();
                });

                return [
                    signedReply($node, $orders[0], 'apt.manager_version', ['version' => '2.8.0']),
                    signedReply($node, $orders[1], 'package.read', ['present' => false, 'coordinate' => null, 'held' => false]),
                ];
            }

            return [signedReply($node, $orders[0], 'apt.plan', ['candidate' => '1.0', 'install' => [['package' => 'tree', 'version' => '1.0']], 'remove' => []])];
        },
        $observed,
    );

    $operation = app(OperationIdempotency::class)->under(
        'tool.install',
        'race-key-1',
        'fp-1',
        fn (): Operation => app(StartToolOperationAction::class)->execute('install', $this->node->id, 'apt', 'tree', null, version: '1.0'),
    );

    expect($operation->id)->toBe($committedId)
        ->and(Operation::query()->count())->toBe(1);
});

it('performs StartToolConvergeAction NATS reads outside DB::transaction and refuses stale Tool state', function (bool $mutateDuringRead): void {
    $tool = Tool::query()->create([
        'node_id' => $this->node->id, 'tool_manager_id' => $this->apt->id, 'package' => 'tree',
        'desired_version' => '1.0', 'installed_version' => '1.0', 'status' => ToolStatus::Installed, 'owned' => true,
    ]);
    $observed = [];
    $call = 0;
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.converge.r1'],
        ['apt.manager_version', 'package.read', 'apt.plan', 'apt.apply', 'file.read', 'apt.index_refresh'],
        [],
        function (int $node, array $orders) use ($tool, $mutateDuringRead, &$call): array {
            $call++;
            if ($call === 1) {
                if ($mutateDuringRead) {
                    concurrentSqliteWrite($this->database, static function (PDO $pdo) use ($tool): void {
                        $stmt = $pdo->prepare('UPDATE tools SET desired_version = ? WHERE id = ?');
                        $stmt->execute(['2.0', $tool->id]);
                    });
                }

                return [
                    signedReply($node, $orders[0], 'file.read', ['state' => 'absent']),
                    signedReply($node, $orders[1], 'file.read', ['state' => 'absent']),
                    signedReply($node, $orders[2], 'file.read', ['state' => 'present', 'type' => 'file']),
                ];
            }

            return [
                signedReply($node, $orders[0], 'apt.manager_version', ['version' => '2.8.0']),
                signedReply($node, $orders[1], 'package.read', ['present' => true, 'coordinate' => '1.0', 'held' => false]),
            ];
        },
        $observed,
    );

    if ($mutateDuringRead) {
        expect(fn () => app(StartToolConvergeAction::class)->execute($this->node, 'req-converge', [$tool->id]))
            ->toThrow(static function (ResourceOperationException $error): void {
                expect($error->errorCode)->toBe('tool.state_invalid')
                    ->and($error->status)->toBe(409);
            });
        expect(Operation::query()->count())->toBe(0);

        return;
    }

    $operation = app(StartToolConvergeAction::class)->execute($this->node, 'req-converge', [$tool->id]);
    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and(array_column($observed, 0))->toContain('http:local-plans', 'nats:capabilities', 'nats:readAll');
})->with(['fresh' => false, 'stale' => true]);

it('performs AddAptRepositoryAction NATS and HTTPS key reads outside DB::transaction and refuses concurrent creation', function (bool $createDuringRead): void {
    $definition = [
        'uris' => ['https://packages.example.test/apt'],
        'suites' => ['stable'],
        'components' => ['main'],
        'signing_key' => ['url' => 'https://packages.example.test/key.gpg', 'fingerprint' => str_repeat('A', 40)],
    ];
    $observed = [];
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.apt_repository_add.r1'],
        ['file.read', 'file.create_if_absent', 'apt.index_refresh'],
        ['apt.index_refresh_require_packages'],
        static fn (int $node, array $orders): array => array_map(
            static fn ($order): array => signedReply($node, $order, 'file.read', ['state' => 'absent']),
            $orders,
        ),
        $observed,
        extraHttp: [
            'https://packages.example.test/key.gpg' => function () use ($definition, $createDuringRead, &$observed) {
                assertOutsideWriteTransaction($this->database, $observed, 'http:apt-key', $createDuringRead ? function (PDO $pdo) use ($definition): void {
                    $stmt = $pdo->prepare('INSERT INTO apt_repositories (node_id, name, definition, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)');
                    $stmt->execute([$this->node->id, 'vendor', json_encode(['name' => 'vendor', ...$definition], JSON_THROW_ON_ERROR), 'ready', '2026-12-07 00:00:00', '2026-12-07 00:00:00']);
                } : null);

                return Http::response('not-a-real-pgp-key', 200);
            },
        ],
    );

    if ($createDuringRead) {
        expect(fn () => app(AddAptRepositoryAction::class)->execute($this->node->id, 'vendor', $definition, 'req-add'))
            ->toThrow(static function (ResourceOperationException $error): void {
                expect($error->errorCode)->toBe('tool.repository_conflict')
                    ->and($error->status)->toBe(409);
            });
        expect(Operation::query()->count())->toBe(0);

        return;
    }

    $operation = app(AddAptRepositoryAction::class)->execute($this->node->id, 'vendor', $definition, 'req-add');
    expect($operation->kind)->toBe('tool.apt_repository_add')
        ->and(array_column($observed, 0))->toContain('http:local-plans', 'nats:capabilities', 'nats:readAll', 'http:apt-key');
})->with(['fresh' => false, 'concurrent add' => true]);

it('performs RemoveAptRepositoryAction NATS reads outside DB::transaction and refuses stale repository state', function (bool $mutateDuringRead): void {
    $definition = [
        'name' => 'vendor',
        'uris' => ['https://packages.example.test/apt'],
        'suites' => ['stable'],
        'components' => ['main'],
        'signing_key' => ['url' => 'https://packages.example.test/key.gpg', 'fingerprint' => str_repeat('A', 40)],
    ];
    $repository = AptRepository::query()->create([
        'node_id' => $this->node->id, 'name' => 'vendor', 'definition' => $definition, 'status' => 'ready',
    ]);
    $observed = [];
    bindOutsideWriterNetworkFakes(
        $this->database,
        $this->store,
        ['tool.apt_repository_remove.r1'],
        ['file.read', 'file.delete_if_digest'],
        ['file.read_content'],
        function (int $node, array $orders) use ($repository, $mutateDuringRead): array {
            if ($mutateDuringRead) {
                concurrentSqliteWrite($this->database, static function (PDO $pdo) use ($repository): void {
                    $stmt = $pdo->prepare('UPDATE apt_repositories SET status = ? WHERE id = ?');
                    $stmt->execute(['failed', $repository->id]);
                });
            }

            return array_map(
                static fn ($order): array => signedReply($node, $order, 'file.read', ['state' => 'absent']),
                $orders,
            );
        },
        $observed,
    );

    if ($mutateDuringRead) {
        expect(fn () => app(RemoveAptRepositoryAction::class)->execute($repository->id, 'req-remove'))
            ->toThrow(static function (ResourceOperationException $error): void {
                expect($error->errorCode)->toBe('tool.repository_conflict')
                    ->and($error->status)->toBe(409);
            });
        expect(Operation::query()->count())->toBe(0);

        return;
    }

    $operation = app(RemoveAptRepositoryAction::class)->execute($repository->id, 'req-remove');
    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and(array_column($observed, 0))->toContain('http:local-plans', 'nats:capabilities', 'nats:readAll');
})->with(['fresh' => false, 'stale' => true]);
