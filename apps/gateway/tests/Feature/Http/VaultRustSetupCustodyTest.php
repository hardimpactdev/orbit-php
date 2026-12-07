<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Vault\Domain\VaultException;
use Orbit\Extensions\Vault\Domain\VaultRustResultProjection;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

it('refuses PHP setup without the Rust plan before recording anything or staging a copy', function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    app(ExtensionStore::class)->set('vault', true);
    config(['orbit.rust_vault_cli' => '']);
    Bus::fake();
    app()->instance(SwampCommandStep::class, new class
    {
        public function executionCopy(): never
        {
            throw new LogicException('Vault setup must not stage a Swamp execution copy.');
        }
    });
    $settings = Setting::query()->count();

    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip])->putJson('/api/v1/vault', [
        'url' => 'https://vault.orbit', 'client_id' => 'fixture-client', 'client_secret' => 'fixture-client-secret',
        'master_password' => 'fixture-master-password', 'organization' => 'Organization', 'collection' => 'Collection',
    ])->assertConflict()->assertJsonPath('error.code', 'vault.executor_unavailable');

    $this->assertDatabaseCount('operations', 0);
    $this->assertDatabaseCount('settings', $settings);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('retains the encrypted Vault setup snapshot and lock until its effects settle', function (OperationStatus $terminal): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-vault-');
    if ($database === false) {
        throw new RuntimeException('Could not create the SQLite fixture database.');
    }
    MigratedDatabaseCopy::write($database);
    config(['database.connections.sqlite.database' => $database, 'orbit.rust_vault_cli' => PHP_BINARY, 'orbit.rust_engine_socket' => '/test/engine.sock']);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
    });
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    app(ExtensionStore::class)->set('vault', true);
    Bus::fake();
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $file = stat($database);
    Http::fake(['*/engine/local-plans' => function () use ($file) {
        expect(DB::transactionLevel())->toBe(0);

        return Http::response(['plans' => ['vault.setup.r1'], 'store' => ['device' => $file['dev'], 'inode' => $file['ino']]]);
    }]);

    $accepted = $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip])->putJson('/api/v1/vault', [
        'url' => 'https://vault.orbit', 'client_id' => 'fixture-client', 'client_secret' => 'fixture-client-secret',
        'master_password' => 'fixture-master-password', 'organization' => 'Organization', 'collection' => 'Collection',
    ])->assertAccepted()->assertJsonMissingPath('data.input.execution_secrets');
    $operation = Operation::query()->findOrFail($accepted->json('data.id'));
    $snapshot = Setting::query()->where('key', 'vault.operation.'.$operation->id)->firstOrFail();
    expect($accepted->getContent())->not->toContain('fixture-client-secret', 'fixture-master-password')
        ->and($snapshot->is_secret)->toBeTrue()
        ->and($snapshot->value)->not->toContain('fixture-client-secret', 'fixture-master-password')
        ->and($operation->state['engine']['vault_snapshot'])->toBe(hash('sha256', $snapshot->value))
        ->and($operation->lock_key)->toBe('vault:'.$gateway->id)
        ->and(RustLocalOperation::owns($operation))->toBeTrue();
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);

    $state = $operation->state;
    $state['engine']['started_ms'] = $state['engine']['finished_ms'] = now()->getTimestampMs();
    $state['engine']['receipt_outcome'] = ['status' => 'succeeded', 'result' => ['outcome' => 'succeeded', 'data' => [
        'backend' => 'configured', 'email' => 'fixture@example.invalid', 'organization_id' => 'org-id', 'organization_name' => 'Organization',
        'collection_id' => 'collection-id', 'collection_name' => 'Collection',
    ]]];
    $effect = ['phase' => 'confirmed', 'organization' => 'org-id', 'collection' => 'collection-id', 'cipher' => 'probe-id'];
    $state['engine']['vault_effects'] = ['probe-create' => $effect, 'probe-delete' => [...$effect, 'phase' => 'issued']];
    $operation->update(['state' => $state]);
    $projection = app(VaultRustResultProjection::class);
    expect(fn () => $projection->applyReceipt($operation))->toThrow(VaultException::class, 'The Vault worker has not settled every admitted effect.');
    expect($operation->refresh()->lock_key)->toBe('vault:'.$gateway->id)
        ->and(Setting::query()->whereKey($snapshot->id)->exists())->toBeTrue()
        ->and(app(VaultSettings::class)->configuration())->toBeNull();

    if ($terminal === OperationStatus::Succeeded) {
        $state['engine']['vault_effects']['probe-delete'] = $effect;
    } else {
        $state['engine']['vault_effects'] = ['probe-create' => [...$effect, 'phase' => 'not_applied', 'cipher' => null]];
        $operation->update(['state' => $state]);
        expect(fn () => $projection->applyReceipt($operation))->toThrow(VaultException::class, 'The Vault worker has not settled every admitted effect.');
        $state['engine']['receipt_outcome'] = [
            'status' => $terminal->value,
            'error_code' => $terminal === OperationStatus::Failed ? 'vault.setup_failed' : null,
            'result' => $terminal === OperationStatus::Failed ? ['error_code' => 'vault.setup_failed'] : [],
        ];
    }
    $operation->update(['state' => $state]);
    $projection->applyReceipt($operation);
    $projection->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe($terminal)
        ->and($operation->lock_key)->toBeNull()
        ->and(app(VaultSettings::class)->configuration()?->collectionId)->toBe($terminal === OperationStatus::Succeeded ? 'collection-id' : null)
        ->and(Setting::query()->whereKey($snapshot->id)->exists())->toBeFalse();
})->with([OperationStatus::Succeeded, OperationStatus::Failed, OperationStatus::Cancelled]);
