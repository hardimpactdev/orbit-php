<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationContribution;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersionCleanup;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\AptRepositoryProjection;
use App\Domain\Tools\ToolConvergeProjection;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use Illuminate\Database\QueryException;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Bus::fake();
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'version-test', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.8', 'public_ssh_host' => '10.44.0.8', 'user' => 'orbit']));
});

function operationVersionsForTest(array $policy, array $custom = []): DirectOperation
{
    config(['operation_versions' => $policy]);
    $provider = new class($custom) implements DirectOperationContribution
    {
        public function __construct(private array $declarations) {}

        public function definitions(): array
        {
            return $this->declarations;
        }
    };
    $direct = new DirectOperation([$provider]);
    app()->instance(DirectOperation::class, $direct);

    return $direct;
}

it('pins the declared workflow, private inputs and projection across upgrades and preserves an idempotent replay after the fence', function (): void {
    $kind = 'fixture.versioned';
    $historical = ['workflow' => 'fixture-versioned-v1', 'projection' => AptRepositoryProjection::class];
    $current = ['workflow' => 'fixture-versioned-v2', 'projection' => ToolConvergeProjection::class];
    operationVersionsForTest([], [$kind => $historical]);
    $store = app(OperationStore::class);
    $key = app(OperationIdempotency::class);
    $key->kind = $kind;
    $key->key = 'version-replay';
    $key->fingerprint = str_repeat('c', 64);
    $operation = $store->create($kind, 'node', 1, $this->node->id, [], 'operator', null)->refresh();
    expect($operation->operation_version)->toBe(1);
    $direct = operationVersionsForTest([$kind => ['current' => 2, 'retained' => [1 => $historical], 'deprecated' => [1]]], [$kind => $current]);
    expect($direct->definition($operation))->toBe($historical)->and($direct->workflowFor($operation))->toBe($historical['workflow'])
        ->and($direct->projection($operation))->toBeInstanceOf(AptRepositoryProjection::class);
    $this->artisan('operations:check-cleanup', ['--fence-only' => true, '--json' => true])->expectsOutput('{"fenced":true}')->assertSuccessful();
    expect(DB::table('deprecated_operation_versions')->where('kind', $kind)->value('eligible_at'))->toBeNull();
    expect($store->create($kind, 'node', 1, $this->node->id, [], 'operator', null)->id)->toBe($operation->id);
    $key->kind = $key->key = $key->fingerprint = null;
    $new = $store->create($kind, 'node', 2, $this->node->id, [], 'operator', null);
    expect($new->operation_version)->toBe(2)->and($direct->workflowFor($new))->toBe($current['workflow']);
    // The previous binary writes no version column and receives the database's v1 default.
    expect(fn () => DB::table('operations')->insert(['kind' => $kind, 'target_type' => 'node', 'target_id' => 3, 'status' => 'queued',
        'node_id' => $this->node->id, 'input' => '{}', 'state' => '{}']))->toThrow(QueryException::class, 'operation.version_deprecated');
    expect(fn () => $operation->forceFill(['operation_version' => 2])->save())->toThrow(QueryException::class, 'operation.version_immutable');
    operationVersionsForTest([], [$kind => $historical]);
    expect(app(DirectOperation::class)->definition($new))->toBeNull();
    $worker = new StartAdmittedSwampRun($new->id);
    $worker->handle(app(StartSwampRun::class), app(ExpireOperationAction::class));
    $worker->failed(new RuntimeException('Old worker stopped'));
    app(StartSwampRun::class)->start($new);
    Bus::assertDispatched(StartAdmittedSwampRun::class, fn ($job): bool => $job->operationId === $new->id && $job->delay !== null);
    expect($new->refresh()->status->value)->toBe('queued')->and($new->attempts)->toBe(0);
    expect($store->fenceAdmission($kind, 'version-replay', str_repeat('c', 64), 'node', 1, $this->node->id, [], 'operator', 'receipt')->id)->toBe($operation->id);
    expect(fn () => $store->create($kind, 'node', 3, $this->node->id, [], 'operator', null))->toThrow(ResourceOperationException::class);
});

it('defers removal for pending children and unproven native terminals until the last affected work drains', function (): void {
    // A three-kind chain that pins its children: fixture.root -> fixture.middle -> fixture.leaf.
    $chain = ['fixture.root' => ['workflow' => 'fixture-root', 'projection' => ToolConvergeProjection::class, 'child_versions' => ['fixture.middle' => 1]],
        'fixture.middle' => ['workflow' => 'fixture-middle', 'projection' => AptRepositoryProjection::class, 'child_versions' => ['fixture.leaf' => 1]],
        'fixture.leaf' => ['workflow' => 'fixture-leaf', 'projection' => ToolConvergeProjection::class]];
    operationVersionsForTest([], $chain);
    $store = app(OperationStore::class);
    $queued = $store->create('fixture.middle', 'task_group', 1, $this->node->id, [], 'operator', null);
    $waiting = $store->create('fixture.leaf', 'node', 2, $this->node->id, [], 'operator', null);
    $waiting->forceFill(['status' => 'waiting'])->save();
    $late = $store->create('fixture.leaf', 'node', 3, $this->node->id, [], 'operator', null);
    $late->forceFill(['status' => 'failed', 'error_code' => 'operation.timed_out', 'state' => ['native_timeout' => ['native_terminal_status' => 'unproven']]])->save();
    $store->create('fixture.root', 'task_group', 4, $this->node->id, [], 'operator', null)->forceFill(['status' => 'succeeded'])->save();
    operationVersionsForTest(['fixture.leaf' => ['deprecated' => [1]]], $chain);
    $cleanup = app(OperationVersionCleanup::class);
    expect($cleanup->check()['versions'][0]['outstanding'])->toBe(3);
    $this->artisan('operations:check-cleanup', ['--json' => true])->assertExitCode(75);
    expect(fn () => $store->create('fixture.middle', 'task_group', 6, $this->node->id, [], 'operator', null))->toThrow(ResourceOperationException::class);
    // The old binary lacks child_versions. An independently persisted transitive edge fences it as well.
    expect(fn () => DB::table('operations')->insert(['kind' => 'fixture.root', 'target_type' => 'task_group', 'target_id' => 9, 'status' => 'queued',
        'node_id' => $this->node->id, 'input' => '{}', 'state' => '{}']))->toThrow(QueryException::class, 'operation.version_deprecated');
    foreach ([$queued, $waiting] as $run) {
        $run->forceFill(['status' => 'succeeded'])->save();
    }
    expect($cleanup->check()['versions'][0]['outstanding'])->toBe(1);
    $late->forceFill(['state' => ['native_timeout' => ['native_terminal_status' => 'failed']]])->save();
    $this->artisan('operations:check-cleanup', ['--json' => true])->assertSuccessful();
    expect(fn () => $late->forceFill(['status' => 'running'])->save())->toThrow(QueryException::class, 'operation.version_retired');
    expect($cleanup->check()['versions'][0])->toBe(['kind' => 'fixture.leaf', 'version' => 1, 'eligible' => true, 'outstanding' => 0]);
});

it('reopens the versions that a rolled-back release admits when it fences before serving again', function (): void {
    $store = app(OperationStore::class);
    $insertV1 = fn (string $kind) => DB::table('operations')->insert(['kind' => $kind, 'target_type' => 'node', 'target_id' => 7,
        'status' => 'queued', 'node_id' => $this->node->id, 'input' => '{}', 'state' => '{}']);
    // Release N moves the kinds to v2 and closes v1. Its cleanup check proves that no v1 work remains.
    operationVersionsForTest(['tool.apt_repository_add' => ['current' => 2, 'deprecated' => [1]], 'fixture.known' => ['current' => 2, 'deprecated' => [1]],
        'fixture.newer' => ['current' => 2, 'deprecated' => [1]]], ['fixture.known' => ['workflow' => 'fixture-known-v2', 'projection' => ToolConvergeProjection::class],
            'fixture.newer' => ['workflow' => 'fixture-newer-v2', 'projection' => ToolConvergeProjection::class]]);
    $this->artisan('operations:check-cleanup', ['--json' => true])->assertSuccessful();
    expect(fn () => $insertV1('tool.apt_repository_add'))->toThrow(QueryException::class, 'operation.version_deprecated')
        ->and(fn () => $insertV1('fixture.known'))->toThrow(QueryException::class, 'operation.version_deprecated');
    $newer = $store->create('tool.apt_repository_add', 'node', 8, $this->node->id, [], 'operator', null);
    $newer->forceFill(['status' => 'succeeded'])->save();
    // The rollback target knows only v1 of tool.apt_repository_add, defines fixture.known without a version policy and
    // does not define fixture.newer at all.
    operationVersionsForTest(['tool.apt_repository_add' => ['current' => 1], 'tool.apt_repository_remove' => ['deprecated' => [1]]],
        ['fixture.known' => ['workflow' => 'fixture-known-v1', 'projection' => ToolConvergeProjection::class]]);
    $this->artisan('operations:check-cleanup', ['--fence-only' => true, '--json' => true])->expectsOutput('{"fenced":true}')->assertSuccessful();
    $insertV1('tool.apt_repository_add');
    $insertV1('fixture.known');
    expect(DB::table('deprecated_operation_versions')->get(['kind', 'version'])->map(fn ($row): string => $row->kind.'@'.$row->version)->all())
        ->toBe(['fixture.newer@1', 'tool.apt_repository_remove@1'])
        ->and(fn () => $insertV1('tool.apt_repository_remove'))->toThrow(QueryException::class, 'operation.version_deprecated')
        ->and(fn () => $insertV1('fixture.newer'))->toThrow(QueryException::class, 'operation.version_deprecated');
    $old = $store->create('tool.apt_repository_add', 'node', 9, $this->node->id, [], 'operator', null);
    expect($old->operation_version)->toBe(1);
    // A forward release closes v1 again.
    operationVersionsForTest(['tool.apt_repository_add' => ['current' => 2, 'deprecated' => [1]]]);
    $this->artisan('operations:check-cleanup', ['--fence-only' => true])->assertSuccessful();
    expect(fn () => $insertV1('tool.apt_repository_add'))->toThrow(QueryException::class, 'operation.version_deprecated');
});

it('rejects version declarations that reuse a native workflow identity', function (): void {
    $old = app(DirectOperation::class)->definition('tool.apt_repository_add');
    expect(fn () => operationVersionsForTest(['tool.apt_repository_add' => ['current' => 2, 'retained' => [1 => $old]]]))->toThrow(LogicException::class, 'distinct native workflow identities');
});

it('counts every affected row beyond one chunk and excludes unrelated work', function (): void {
    $rows = [];
    foreach (range(1, 1005) as $id) {
        $rows[] = ['kind' => 'tool.apt_repository_add', 'target_type' => 'node', 'target_id' => $id, 'node_id' => $this->node->id,
            'input' => '{}', 'state' => '{}', 'status' => 'queued'];
    }
    foreach (array_chunk($rows, 100) as $chunk) {
        DB::table('operations')->insert($chunk);
    }
    DB::table('operations')->insert([...$rows[0], 'kind' => 'unrelated.work']);
    operationVersionsForTest(['tool.apt_repository_add' => ['deprecated' => [1]]]);
    expect(app(OperationVersionCleanup::class)->check()['versions'][0]['outstanding'])->toBe(1005);
});

it('rolls back an interrupted ledger migration and replays a committed migration without rebuilding the ledger', function (): void {
    $ledger = require database_path('migrations/2027_03_08_000004_pin_operation_versions.php');
    $launch = require database_path('migrations/2027_03_08_000005_fence_conn_launch_retries.php');
    $launch->down();
    $ledger->down();
    $row = DB::table('operations')->insertGetId(['kind' => 'proof.command', 'target_type' => 'node', 'target_id' => $this->node->id,
        'node_id' => $this->node->id, 'input' => '{}', 'state' => '{}', 'status' => 'queued']);
    DB::statement('CREATE TABLE fixture_ledger_references (operation_id integer REFERENCES operations(id) ON DELETE CASCADE)');
    DB::table('fixture_ledger_references')->insert(['operation_id' => $row]);
    $interrupt = true;
    DB::connection()->beforeExecuting(function (string $sql) use (&$interrupt): void {
        if ($interrupt && str_contains($sql, 'CREATE TRIGGER IF NOT EXISTS operations_version_immutable')) {
            $interrupt = false;
            throw new RuntimeException('fixture.ledger_interrupted');
        }
    });
    expect(fn () => $ledger->up())->toThrow(RuntimeException::class, 'fixture.ledger_interrupted');
    expect(Schema::hasColumn('operations', 'operation_version'))->toBeFalse()
        ->and(Schema::hasTable('deprecated_operation_versions'))->toBeFalse();
    $ledger->up();
    $ledger->up(); // SQLite committed, then the process died before Laravel logged the migration.
    expect(DB::table('operations')->where('id', $row)->value('operation_version'))->toBe(1)
        ->and((int) DB::table('fixture_ledger_references')->value('operation_id'))->toBe($row);
    $launch->up();
    $ledger->up();
    $fence = DB::table('sqlite_schema')->where('name', 'operations_version_admission')->value('sql');
    expect($fence)->toContain('launch_retry_requests.application.id');
});
