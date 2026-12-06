<?php

declare(strict_types=1);

use App\Domain\Engine\EngineKinds;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Route;
use Illuminate\Support\Facades\Schema;

uses(LazilyRefreshDatabase::class);

it('serves no durable launch endpoint or contract', function (): void {
    foreach ([
        ['POST', 'launches', 'create'],
        ['GET', 'launches', 'list'],
        ['GET', 'launches/1', 'show'],
        ['POST', 'launches/1/cancel', 'cancel'],
        ['POST', 'launches/1/retry', 'retry'],
    ] as [$method, $path, $name]) {
        $this->json($method, '/api/v1/conn/'.$path)->assertNotFound();
        expect(Route::has('conn:launch:'.$name))->toBeFalse();
    }
    expect(Route::has(['conn:reservation:create', 'conn:instance:create', 'conn:instance:complete', 'conn:instance:destroy',
        'conn:environment:cleanup', 'instance:create', 'instance:wake', 'instance:complete', 'instance:sleep', 'instance:destroy']))->toBeTrue();

    $openApi = json_decode(file_get_contents(base_path('../../docs/openapi.json')), true, flags: JSON_THROW_ON_ERROR);
    $mcp = file_get_contents(resource_path('mcp/tools.json'));
    expect(array_keys($openApi['paths']))->not->toContain(
        '/api/v1/conn/launches', '/api/v1/conn/launches/{operation_id}',
        '/api/v1/conn/launches/{operation_id}/cancel', '/api/v1/conn/launches/{operation_id}/retry',
    )->and($openApi['components']['schemas'])->not->toHaveKey('ConnLaunchSnapshot')
        ->and($mcp)->not->toContain('conn-launch-')
        ->and(Operation::query()->count())->toBe(0);
});

it('has no launch kind, worker or intent schema on a fresh install', function (): void {
    foreach (['conn.launch', 'conn.launch_dispatch', 'conn.launch_inspect'] as $kind) {
        expect(OperationKinds::definitions())->not->toHaveKey($kind)
            ->and(EngineKinds::Definitions)->not->toHaveKey($kind)
            ->and(app(DirectOperation::class)->definition($kind))->toBeNull();
    }
    expect(Schema::hasTable('conn_launch_intents'))->toBeFalse()
        ->and(Schema::hasColumn('executor_wake_notices', 'reconcile_conn'))->toBeFalse()
        ->and(DB::table('sqlite_schema')->where('name', 'operations_version_launch_retry')->exists())->toBeFalse()
        ->and(DB::table('sqlite_schema')->where('name', 'operations_version_admission')->value('sql'))->not->toContain('conn.launch');
});

it('fails open launch work on upgrade and keeps shared work and Operation history', function (): void {
    // Restore the preceding schema and plant historical inputs, including both recorded styles of child ownership.
    $migration = require database_path('migrations/2027_04_08_000002_remove_conn_launches.php');
    $migration->down();
    $record = static fn (string $kind, array $fields = []): Operation => Operation::query()->create([
        'kind' => $kind, 'target_type' => 'instance', 'target_id' => 41, 'status' => OperationStatus::Queued,
        'input' => [], 'state' => [], ...$fields,
    ]);

    $parent = $record('conn.launch', ['status' => OperationStatus::Waiting, 'current_step' => 'workspace']);
    DB::table('conn_launch_intents')->insert(['operation_id' => $parent->id, 'request' => 'encrypted historical intent']);
    $dispatch = $record('conn.launch_dispatch', ['parent_operation_id' => $parent->id, 'status' => OperationStatus::Running, 'sequence' => 5]);
    $create = $record('instance.create', ['input' => ['conn_launch_operation_id' => $parent->id],
        'lock_key' => 'instance:41', 'current_step' => 't3', 'state' => ['native_progress' => [
            'steps' => ['t3' => ['status' => 'running']], 'active' => ['t3' => '2026-12-01T10:00:00Z'],
        ]]]);
    $sharedWake = $record('instance.wake', ['parent_operation_id' => $parent->id,
        'state' => ['conn_launch_owner' => $parent->id, 'wake_shared' => true], 'target_id' => 42, 'lock_key' => 'instance:42']);
    $restore = $record('instance.sleep', ['parent_operation_id' => $parent->id, 'target_id' => 43, 'lock_key' => 'instance:43']);
    $borrowed = $record('instance.complete');
    $parent->update(['state' => ['launch_children' => ['completion_operation_id' => ['id' => $borrowed->id, 'owned' => false]]]]);
    $historical = $record('conn.launch_inspect', ['parent_operation_id' => $parent->id,
        'status' => OperationStatus::Succeeded, 'result' => ['accepted' => true], 'finished_at' => now()->subDay()]);
    $unrelated = $record('instance.destroy');
    DB::table('route_publication_holds')->insert(['node_id' => 2, 'operation_id' => $create->id]);
    DB::table('operation_engine_steps')->insert([
        'operation_id' => $dispatch->id, 'name' => 'send', 'node_id' => 2, 'action' => 'conn.guest_thread.send',
        'target' => '2', 'after' => '[]', 'status' => 'sent', 'budget_ms' => 500, 'resend_ms' => 100, 'resend_at_ms' => 123,
    ]);

    $migration->up();
    $migration->up(); // A restart after the transaction commits can replay the forward migration.

    foreach ([$parent, $dispatch, $create, $restore] as $operation) {
        expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
            ->and($operation->error_code)->toBe('conn.launch_removed')
            ->and($operation->lock_key)->toBeNull()
            ->and($operation->finished_at)->not->toBeNull();
    }
    expect($dispatch->parent_operation_id)->toBe($parent->id)->and($dispatch->sequence)->toBe(6)
        ->and($create->state['native_progress']['steps']['t3']['status'])->toBe('interrupted')
        ->and(DB::table('operation_engine_steps')->where('operation_id', $dispatch->id)->value('status'))->toBe('skipped')
        ->and(DB::table('route_publication_holds')->where('operation_id', $create->id)->exists())->toBeFalse()
        ->and($historical->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($historical->result)->toBe(['accepted' => true])
        ->and($sharedWake->refresh()->status)->toBe(OperationStatus::Queued)->and($sharedWake->lock_key)->toBe('instance:42')
        ->and($borrowed->refresh()->status)->toBe(OperationStatus::Queued)
        ->and($unrelated->refresh()->status)->toBe(OperationStatus::Queued)
        ->and(Operation::query()->count())->toBe(8)
        ->and(Operation::query()->publiclyVisible()->whereKey($parent->id)->exists())->toBeFalse()
        ->and(Operation::query()->publiclyVisible()->whereKey($create->id)->exists())->toBeTrue()
        ->and(Schema::hasTable('conn_launch_intents'))->toBeFalse()
        ->and(DB::table('sqlite_schema')->where('name', 'operations_version_launch_retry')->exists())->toBeFalse();
});
