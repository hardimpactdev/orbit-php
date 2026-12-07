<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Activity;
use App\Models\DatabaseConnection;
use App\Models\DatabaseExecutionIntent;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip]);
    $this->server = DatabaseServer::query()->create([
        'slug' => 'adopted-valkey', 'driver' => 'redis', 'node_id' => $this->gateway->id,
        'tag' => '8.1', 'port' => 6379, 'status' => 'active', 'default_open' => true,
        'root_password' => 'database-update-secret-sentinel',
    ]);
    $this->path = '/api/v1/database-servers/adopted-valkey';
    app()->instance(SwampDispatch::class, new class
    {
        public function start(Operation $operation): never
        {
            throw new LogicException('A Database server close must not start Swamp.');
        }
    });
});

it('requires an explicit JSON true before recording any intent', function (array $body): void {
    $this->patchJson($this->path, $body)->assertUnprocessable();
    expect(Operation::query()->count())->toBe(0)
        ->and(DatabaseExecutionIntent::query()->count())->toBe(0)
        ->and($this->server->refresh()->default_open)->toBeTrue();
})->with([
    'missing' => [[]], 'false' => [['require_password' => false]],
    'string' => [['require_password' => 'true']], 'number' => [['require_password' => 1]],
    'null' => [['require_password' => null]],
    'other setting' => [['require_password' => true, 'default_open' => true]],
]);

it('refuses HTTP close with nothing recorded when Rust is disabled or excluded', function (bool $open, string $families): void {
    config([
        'orbit.rust_families' => $families,
        'orbit.rust_socket' => '/test/backend.sock',
        'orbit.rust_excluded_operations' => 'database_server.close',
    ]);
    $this->server->update(['default_open' => $open]);

    $this->withHeader('Idempotency-Key', 'close-without-executor')
        ->patchJson($this->path, ['require_password' => true])
        ->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');

    expect(Operation::query()->count())->toBe(0)
        ->and(DatabaseExecutionIntent::query()->count())->toBe(0)
        ->and(Activity::query()->where('command', 'database:server:update')->count())->toBe(0)
        ->and($this->server->refresh()->default_open)->toBe($open);
})->with([[true, ''], [false, 'database_server']]);

it('refuses MCP close with nothing recorded when Rust is disabled', function (): void {
    config(['app.url' => 'https://gateway.orbit', 'orbit.rust_families' => '']);
    $response = $this->postJson('https://gateway.orbit/mcp', [
        'jsonrpc' => '2.0',
        'id' => 1,
        'method' => 'tools/call',
        'params' => [
            'name' => 'database-server-update',
            'arguments' => ['database_server' => 'adopted-valkey', 'require_password' => true],
        ],
    ])->assertOk()->assertJsonPath('result.isError', true);

    expect($response->getContent())->toContain('database.executor_unavailable')
        ->and(Operation::query()->count())->toBe(0)
        ->and(DatabaseExecutionIntent::query()->count())->toBe(0)
        ->and(Activity::query()->where('command', 'database:server:update')->count())->toBe(0)
        ->and($this->server->refresh()->default_open)->toBeTrue();
});

it('keeps the driver lifecycle and connection password guards', function (string $guard, string $code, int $status): void {
    match ($guard) {
        'driver' => $this->server->update(['driver' => 'mysql']),
        'inactive' => $this->server->update(['status' => 'failed']),
        'password' => DatabaseConnection::query()->create([
            'slug' => 'passwordless', 'driver' => 'redis', 'node_id' => $this->gateway->id,
            'host' => '10.44.0.1', 'port' => 6379, 'database_server_id' => $this->server->id,
        ]),
    };
    $this->patchJson($this->path, ['require_password' => true])->assertStatus($status)->assertJsonPath('error.code', $code);
    expect(Operation::query()->count())->toBe(0)->and(DatabaseExecutionIntent::query()->count())->toBe(0);
})->with([
    ['driver', 'database.driver_unsupported', 422],
    ['inactive', 'database.server_inactive', 409],
    ['password', 'database.server_in_use', 409],
]);

it('removes the old close route', function (): void {
    $this->postJson($this->path.'/close')->assertNotFound();
    expect(app('router')->getRoutes()->getByName('database:server:close'))->toBeNull();
});

it('selects the Rust route for a keyed close when the server socket is configured', function (): void {
    config(['orbit.rust_families' => 'database_server', 'orbit.rust_socket' => sys_get_temp_dir().'/orbit-database-'.bin2hex(random_bytes(8)).'.sock']);

    $this->withHeader('Idempotency-Key', 'selected-close')
        ->patchJson($this->path, ['require_password' => true])
        ->assertServiceUnavailable()
        ->assertJsonPath('error.code', 'database_server.gateway_unavailable');

    expect(Operation::query()->count())->toBe(0)
        ->and(DatabaseExecutionIntent::query()->count())->toBe(0)
        ->and($this->server->refresh()->default_open)->toBeTrue();
});
