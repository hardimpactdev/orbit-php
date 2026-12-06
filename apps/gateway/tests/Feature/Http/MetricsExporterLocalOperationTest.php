<?php

declare(strict_types=1);

use App\Actions\Nodes\AdmitNodeRoleOperationAction;
use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Http;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->database = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-metrics-');
    if ($this->database === false) {
        throw new RuntimeException('Could not create the SQLite fixture database.');
    }
    MigratedDatabaseCopy::write($this->database);
    config(['database.connections.sqlite.database' => $this->database,
        'orbit.rust_engine_socket' => '/test/engine.sock']);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(function (): void {
        DB::purge('sqlite');
        unlink($this->database);
    });

    $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $this->gateway = $node('gateway', '10.44.0.1');
    $this->gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $this->target = $node('target', '10.44.0.2');
    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip]);
    $this->url = '/api/v1/metrics/exporters/'.$this->target->id;
    $this->preferences = app(ExporterPreferenceRepository::class);
    $store = stat($this->database);
    $this->worker = ['plans' => [RustLocalOperation::MetricsExporter], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']]];
    Bus::fake();
});

it('keeps the original full 202 even when a zero-step start settles before the response', function (bool $enabled): void {
    $before = $enabled ? ExporterPreference::Disabled : ExporterPreference::Enabled;
    $after = $enabled ? ExporterPreference::Enabled : ExporterPreference::Disabled;
    $this->preferences->put($this->target->id, $before);
    $transactionLevel = null;
    Http::fake(['*/engine/local-plans' => function () use (&$transactionLevel) {
        $transactionLevel = DB::transactionLevel();

        return Http::response($this->worker);
    }]);
    Event::fake([RecordBroadcast::class]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once()->andReturnUsing(function (int $id): void {
        DB::table('operations')->where('id', $id)->update(['status' => 'succeeded', 'sequence' => 2]);
    });

    $verb = $enabled ? 'putJson' : 'deleteJson';
    $headers = ['Idempotency-Key' => 'exporter-r3'];
    $started = $this->{$verb}($this->url, [], $headers)->assertAccepted()
        ->assertJsonPath('data.status', 'queued')->assertJsonPath('data.sequence', 1)
        ->assertJsonPath('data.input.enabled', $enabled)->assertJsonPath('data.input.runtime', null)
        ->assertJsonPath('data.input.ssh_execution.target.host_keys', ['ssh-ed25519 test-key'])
        ->assertJsonPath('data.input.scrape_wait.0', 'timeout');
    $created = Event::dispatched(RecordBroadcast::class, fn (RecordBroadcast $notice): bool => $notice->type->value === 'operation.created')->sole()[0];
    $id = $started->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect($transactionLevel)->toBe(0)
        ->and($operation->operation_version)->toBe(1)
        ->and($operation->state['engine']['observed_preference'])->toBe($after->value)
        ->and($operation->state['engine']['start_pending'])->toBeTrue()
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($operation->state['swamp_run_id'])->toBe('engine-'.$id)
        ->and($operation->state['engine']['deadline_ms'])->toBe((int) $operation->created_at->copy()->addSeconds(600)->getTimestampMs())
        ->and($this->preferences->get($this->target->id))->toBe($after);
    $this->assertDatabaseCount('operation_engine_steps', 0);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    $this->{$verb}($this->url, [], $headers)->assertAccepted()
        ->assertJsonPath('data.id', $id)->assertJsonPath('data.status', 'succeeded');
    $this->{$verb}('/api/v1/metrics/exporters/'.$this->gateway->id, [], $headers)->assertConflict();
    Http::assertSentCount(1);
    $this->getJson('/api/v1/operations/'.$id)->assertOk()
        ->assertJsonPath('data.input.enabled', $enabled)->assertJsonPath('data.input.service', null)
        ->assertJsonMissingPath('data.input.ssh_execution')->assertJsonMissingPath('data.input.scrape_wait')
        ->assertJsonPath('data.steps', []);

    expect($created->channel)->toBe('orbit')->and($created->broadcastWith()['data'])->toBe([
        'id' => $id, 'kind' => $operation->kind, 'target_type' => 'metrics', 'target_id' => $this->target->id,
        'status' => 'queued', 'sequence' => 1, 'current_step' => null,
    ]);
})->with(['enable' => true, 'disable' => false]);

it('runs Enable on the local plan whatever the stored preference', function (string $guard): void {
    match ($guard) {
        'same preference' => $this->preferences->put($this->target->id, ExporterPreference::Enabled),
        'missing preference' => DB::table('settings')->where('key', ExporterPreferenceRepository::KEY)->delete(),
        default => throw new LogicException('Unknown test guard'),
    };
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $id = $this->putJson($this->url)->assertAccepted()->json('data.id');
    expect(RustLocalOperation::owns(Operation::query()->findOrFail($id)))->toBeTrue()
        ->and($this->preferences->get($this->target->id))->toBe(ExporterPreference::Enabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with(['same preference', 'missing preference']);

it('refuses Enable with no Swamp start when the request or the shared worker is outside the approved slice', function (string $guard, int $status, string $code): void {
    $this->preferences->put($this->target->id, ExporterPreference::Disabled);
    $worker = $this->worker;
    match ($guard) {
        'assignment' => $this->gateway->roles()->create(['role' => 'metrics', 'status' => 'provisioning']),
        'transition' => Operation::query()->create(['kind' => 'metrics.disable', 'target_type' => 'metrics', 'target_id' => $this->target->id,
            'node_id' => $this->target->id, 'input' => [], 'status' => 'queued']),
        'version' => config(['operation_versions' => ['metrics.exporter_enable' => ['current' => 2]]]),
        'wrong store' => $worker['store']['inode']++,
        'worker unavailable' => null,
        default => throw new LogicException('Unknown test guard'),
    };
    Http::fake(['*/engine/local-plans' => $guard === 'worker unavailable' ? Http::failedConnection() : Http::response($worker)]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $before = Operation::query()->count();
    $this->putJson($this->url)->assertStatus($status)->assertJsonPath('error.code', $code);
    expect(Operation::query()->count())->toBe($before)
        ->and($this->preferences->get($this->target->id))->toBe(ExporterPreference::Disabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with([
    'assignment' => ['assignment', 409, 'operation.target_busy'],
    'transition' => ['transition', 409, 'operation.target_busy'],
    'version' => ['version', 503, 'operation.kind_unavailable'],
    'wrong store' => ['wrong store', 503, 'operation.kind_unavailable'],
    'worker unavailable' => ['worker unavailable', 503, 'operation.kind_unavailable'],
]);

it('rechecks assignments after the preflight and keeps the Disable target rejection', function (): void {
    $this->preferences->put($this->target->id, ExporterPreference::Disabled);
    Http::fake(['*/engine/local-plans' => function () {
        $this->target->roles()->create(['role' => 'metrics', 'status' => 'provisioning']);

        return Http::response($this->worker);
    }]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $this->putJson($this->url)->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    $this->deleteJson($this->url)->assertUnprocessable()->assertJsonPath('error.code', 'node.role_conflict');
    Http::assertSentCount(1);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    expect($this->preferences->get($this->target->id))->toBe(ExporterPreference::Disabled);
});

it('rejects Disable when a target assignment appears between the preflight and writer', function (): void {
    $this->preferences->put($this->target->id, ExporterPreference::Enabled);
    Http::fake(['*/engine/local-plans' => function () {
        $this->target->roles()->create(['role' => 'metrics', 'status' => 'provisioning']);

        return Http::response($this->worker);
    }]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $this->deleteJson($this->url)->assertUnprocessable()->assertJsonPath('error.code', 'node.role_conflict');
    $this->assertDatabaseCount('operations', 0);
    expect($this->preferences->get($this->target->id))->toBe(ExporterPreference::Enabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('leaves authorization, canonical SSH refusal and transactional rollback with PHP', function (): void {
    $this->preferences->put($this->target->id, ExporterPreference::Disabled);
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $this->withServerVariables(['REMOTE_ADDR' => $this->target->wireguard_ip])
        ->putJson($this->url)->assertForbidden();
    Http::assertNothingSent();
    config(['swamp.ssh_public_key' => 'invalid']);
    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip])
        ->putJson($this->url)->assertServiceUnavailable()->assertJsonPath('error.code', 'swamp.ssh_identity_unavailable');
    $this->assertDatabaseCount('operations', 0);
    expect($this->preferences->get($this->target->id))->toBe(ExporterPreference::Disabled);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('recovers the lost zero-step start and sends distinct cancel and due wakes', function (): void {
    $this->preferences->put($this->target->id, ExporterPreference::Enabled);
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->freezeSecond();
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->andThrow(new RuntimeException('test lost start'));
    $id = $this->deleteJson($this->url)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect($operation->sequence)->toBe(1)->and(RustLocalOperation::owns($operation))->toBeTrue();
    $expire = app(ExpireOperationAction::class);
    $job = new ReconcileSwampOperations;
    $step = app(SwampCommandStep::class);
    $this->travel(31)->seconds();
    $bus->shouldReceive('publishStart')->once()->with($id);
    $job->settleOne($id, $step, $expire);
    $job->handle($step, $expire);
    $this->assertDatabaseCount('operation_engine_steps', 0);

    Event::fake([RecordBroadcast::class]);
    $cancel = fn () => $this->call('POST', '/api/v1/operations/'.$id.'/cancel', server: [
        'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json',
    ], content: '{}');
    $bus->shouldReceive('nudge')->once()->with($id, Mockery::pattern('/^cancel-\\d+$/'));
    $cancel()->assertOk()->assertJsonPath('data.cancel_requested', true);
    $notices = Event::dispatched(RecordBroadcast::class, fn (RecordBroadcast $notice): bool => $notice->type->value === 'operation.updated')
        ->map(static fn (array $args): RecordBroadcast => $args[0]);
    expect($notices->pluck('channel')->all())->toBe(['operation.'.$id, 'orbit'])
        ->and($notices->map(static fn (RecordBroadcast $notice): int => $notice->broadcastWith()['data']['sequence'])->values()->all())->toBe([2, 2]);
    $cancel()->assertOk()->assertJsonPath('data.sequence', 2);

    $this->travel(10)->minutes();
    expect(OperationRunBudgets::seconds($operation))->toBe(600)
        ->and($expire->execute($operation->refresh())->status->value)->toBe('queued');
    $bus->shouldReceive('nudge')->once()->with($id, Mockery::pattern('/^nudge-\\d+$/'));
    $job->handle($step, $expire);
    expect($operation->refresh()->state['engine']['start_pending'])->toBeTrue()
        ->and($operation->state)->not->toHaveKey('native_cancel_requested_at');
});

it('keeps qualified terminal results out of native budget history', function (): void {
    $this->preferences->put($this->target->id, ExporterPreference::Disabled);
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $id = $this->putJson($this->url)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    $state = $operation->state;
    $state['engine']['start_pending'] = false;
    $operation->forceFill(['status' => 'succeeded', 'state' => $state, 'started_at' => now()->subMinutes(40), 'finished_at' => now()])->save();
    expect(RustLocalOperation::owns($operation))->toBeTrue()
        ->and(OperationRunBudgets::historySeconds($operation->kind))->toBe(1800);
    $stock = $operation->replicate();
    $stock->forceFill(['state' => ['swamp_run_id' => 'native-run'], 'started_at' => now()->subMinutes(5)])->save();
    expect(OperationRunBudgets::historySeconds($operation->kind))->toBe(900);
});

it('refuses another Metrics role or credential mutation while one holds the role', function (string $kind, string $method, string $path): void {
    Operation::query()->create([
        'kind' => $kind, 'target_type' => 'metrics', 'target_id' => $this->target->id,
        'node_id' => $this->target->id, 'input' => [], 'status' => 'queued',
    ]);

    $this->call($method, $path, server: ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'],
        content: $method === 'DELETE' ? '{"force":true}' : '{}')
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');

    $this->assertDatabaseCount('operations', 1);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with([
    ['metrics.enable', 'POST', '/api/v1/metrics/credentials/reset'],
    ['metrics.credentials_reset', 'DELETE', '/api/v1/metrics'],
    ['metrics.credentials_reset', 'POST', '/api/v1/metrics/credentials/reset'],
]);

it('blocks credential reset while a generic Metrics role mutation is open', function (string $kind): void {
    Operation::query()->create([
        'kind' => $kind, 'target_type' => 'node', 'target_id' => $this->target->id,
        'node_id' => $this->target->id, 'input' => ['role' => 'metrics'], 'status' => 'running',
        'lock_key' => 'node:'.$this->target->id,
    ]);

    $this->call('POST', '/api/v1/metrics/credentials/reset', server: ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], content: '{}')
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');

    $this->assertDatabaseCount('operations', 1);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with(['node.role_add', 'node.role_converge', 'node.role_remove', 'node.role_relocate']);

it('blocks generic Metrics role mutations during credential reset', function (string $mutation): void {
    Operation::query()->create([
        'kind' => 'metrics.credentials_reset', 'target_type' => 'metrics', 'target_id' => $this->gateway->id,
        'node_id' => $this->gateway->id, 'input' => [], 'status' => 'running', 'lock_key' => 'metrics:role',
    ]);

    $action = app(AdmitNodeRoleOperationAction::class);
    expect(fn () => match ($mutation) {
        'add' => $action->add($this->target, RoleName::Metrics),
        'converge' => $action->add($this->target, RoleName::Metrics, converge: true),
        'remove' => $action->remove($this->target, RoleName::Metrics, force: true),
        'relocate' => $action->relocate($this->target, RoleName::Metrics),
    })->toThrow(ResourceOperationException::class, 'Another Metrics Operation holds the role or its credential.');

    $this->assertDatabaseCount('operations', 1);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with(['add', 'converge', 'remove', 'relocate']);

it('refuses a credential reset that reaches PHP instead of the Rust metrics family, recording nothing', function (string $families): void {
    config(['orbit.rust_families' => $families, 'orbit.rust_socket' => '']);
    $this->target->roles()->create(['role' => RoleName::Metrics, 'status' => 'active']);
    $scope = new SettingScope(SettingScopeType::Node, $this->target->id);
    $settings = app(SettingRepository::class);
    $settings->put($scope, NativeMetricsCredentialManager::ActivePasswordKey, 'credential-fixture', SettingValueProtection::Secret);
    Http::fake();
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->never();

    $this->call('POST', '/api/v1/metrics/credentials/reset', server: ['CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], content: '{}')
        ->assertConflict()->assertJsonPath('error.code', 'metrics.executor_unavailable');

    expect($settings->get($scope, NativeMetricsCredentialManager::PendingPasswordKey))->toBeNull();
    $this->assertDatabaseCount('operations', 0);
    $this->assertDatabaseCount('operation_engine_steps', 0);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    Http::assertNothingSent();
})->with([
    'metrics family selected' => ['metrics'],
    'all families off' => [''],
]);

it('hands a credential reset receipt to the Rust worker, while other local plans keep dropping theirs', function (): void {
    config(['orbit.rust_engine_socket' => '/test/engine.sock']);
    $now = now()->getTimestampMs();
    $local = function (string $kind, array $input, string $lock) use ($now): Operation {
        $operation = Operation::query()->create([
            'operation_version' => 1, 'kind' => $kind, 'target_type' => 'metrics', 'target_id' => $this->target->id,
            'node_id' => $this->target->id, 'input' => $input, 'status' => 'running', 'lock_key' => $lock,
        ]);
        $operation->forceFill(['state' => ['engine' => ['owner' => 'rust', 'local_plan' => $kind === 'metrics.credentials_reset' ? $kind : RustLocalOperation::MetricsExporter,
            'deadline_ms' => $now + 900_000, 'budget_seconds' => 900, 'start_pending' => false], 'swamp_run_id' => 'engine-'.$operation->id]])->save();

        return $operation->refresh();
    };
    $reset = $local('metrics.credentials_reset', ['address' => '10.44.0.2', 'pending_fingerprint' => str_repeat('a', 64)], MetricsMutationFence::LockKey);
    expect(RustLocalOperation::owns($reset))->toBeTrue()
        ->and(RustLocalOperation::receivesReceipts($reset))->toBeTrue();

    Http::fake(['*/engine/receipt' => Http::response(null, 204)]);
    $receipt = ['node' => $this->target->id, 'line' => ['operation' => $reset->id.':rotate', 'status' => 'output', 'stdout' => '{"verified":true}']];
    expect(app(RustEngineWorker::class)->deliverIfOwned($reset->id, 'receipt', $receipt))->toBeTrue();
    Http::assertSent(fn ($request): bool => str_ends_with($request->url(), '/engine/receipt')
        && $request['line']['operation'] === $reset->id.':rotate');

    expect(RustLocalOperation::receivesReceipts(Operation::query()->make(['kind' => 'metrics.exporter_enable'])))->toBeFalse();
});
