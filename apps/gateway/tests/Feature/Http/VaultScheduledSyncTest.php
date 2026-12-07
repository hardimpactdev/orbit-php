<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Vault\Actions\SyncVaultAction;
use Orbit\Extensions\Vault\Domain\VaultConfiguration;
use Orbit\Extensions\Vault\Domain\VaultCredentials;
use Orbit\Extensions\Vault\Domain\VaultSettings;

uses(LazilyRefreshDatabase::class);

/** A Gateway with Vault set up and never verified, so the scheduler's sync is due. */
function scheduled_vault_gateway(): Node
{
    config(['orbit.rust_engine_socket' => '/test/engine.sock']);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    app(VaultSettings::class)->put(new VaultConfiguration(
        new VaultCredentials('https://vault.orbit', 'user.fixture', 'fixture-secret', 'fixture-password', '0f1e2d3c-4b5a-4978-8695-a4b3c2d1e0f9'),
        'fixture@example.invalid', 'org-id', 'Organization', 'collection-id', 'Collection',
    ));

    return $gateway;
}

it('admits the scheduled sync on the Rust worker, as the Gateway, with no Swamp run', function (): void {
    $gateway = scheduled_vault_gateway();
    $operation = Operation::query()->create([
        'kind' => 'vault.sync', 'target_type' => 'vault', 'target_id' => $gateway->id, 'node_id' => $gateway->id,
        // Stands for the Operation the worker records; finished, so the scheduler finds no Vault Operation running.
        'status' => OperationStatus::Succeeded, 'input' => [], 'triggered_by' => 'schedule',
    ]);
    $sent = [];
    Http::fake(['*/engine/credential-admission' => function (Request $request) use (&$sent, $operation) {
        $sent[] = $request->data();

        return Http::response(['data' => ['id' => $operation->id, 'kind' => 'vault.sync']], 202);
    }]);

    expect(app(SyncVaultAction::class)->scheduled()?->id)->toBe($operation->id)
        ->and($sent)->toHaveCount(1)
        ->and($sent[0]['caller'])->toBe($gateway->id)
        ->and($sent[0]['replay'])->toBeNull()
        ->and($sent[0]['operation'])->toBe(['kind' => 'vault', 'input' => ['action' => 'sync', 'scheduled' => true]])
        ->and(app(VaultSettings::class)->lastError())->toBeNull();
});

it('records a skipped scheduled sync once when the worker cannot run it, and starts nothing', function (): void {
    scheduled_vault_gateway();
    Http::fake(['*/engine/credential-admission' => Http::response(['error' => [
        'code' => 'vault.worker_unavailable', 'message' => 'The Gateway\'s Vault worker cannot run this operation.',
        'details' => ['reason' => 'cli_unavailable'],
    ]], 409)]);

    $settings = app(VaultSettings::class);
    expect(app(SyncVaultAction::class)->scheduled())->toBeNull()
        ->and($settings->lastError())->toBe(['code' => 'vault.worker_unavailable',
            'message' => "The scheduled sync was skipped: the Gateway's Vault worker is unavailable (cli_unavailable)."]);
    $stored = DB::table('settings')->where('key', 'vault.last_error')->first(['id', 'updated_at']);

    $this->travel(5)->minutes();
    expect(app(SyncVaultAction::class)->scheduled())->toBeNull()
        ->and(DB::table('settings')->where('key', 'vault.last_error')->first(['id', 'updated_at']))->toEqual($stored)
        ->and(Operation::query()->where('kind', 'vault.sync')->count())->toBe(0);
});

it('reports an expired worker admission as a skipped scheduled sync', function (): void {
    scheduled_vault_gateway();
    Http::fake(function (Request $request, array $options) {
        expect($options['timeout'])->toBe(40)
            ->and($options['connect_timeout'])->toBe(1);

        return Http::response(['error' => ['code' => 'operation.admission_unavailable']], 408);
    });

    expect(app(SyncVaultAction::class)->scheduled())->toBeNull()
        ->and(app(VaultSettings::class)->lastError())->toBe([
            'code' => 'vault.worker_unavailable',
            'message' => "The scheduled sync was skipped: the Gateway's Vault worker is unavailable (plan_unavailable).",
        ])
        ->and(Operation::query()->where('kind', 'vault.sync')->count())->toBe(0);
    Http::assertSentCount(1);
});
