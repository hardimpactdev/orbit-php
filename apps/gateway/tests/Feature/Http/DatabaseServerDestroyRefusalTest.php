<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Activity;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $this->process = Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $gateway->id, 'name' => 'server-to-remove',
        'runtime' => 'docker', 'runtime_config' => ['image' => 'mysql:8.4'], 'restart_policy' => 'always',
        'desired_state' => 'running', 'status' => 'active',
    ]);
    $this->server = DatabaseServer::query()->create([
        'slug' => 'server-to-remove', 'driver' => 'mysql', 'node_id' => $gateway->id, 'status' => 'active',
        'tag' => '8.4', 'port' => 3306, 'root_password' => 'fixture-only', 'process_id' => $this->process->id,
    ]);
    $this->path = '/api/v1/database-servers/'.$this->server->slug;
    Bus::fake([StartAdmittedSwampRun::class]);
});

afterEach(function (): void {
    $this->assertDatabaseHas('database_servers', ['id' => $this->server->id, 'status' => 'active', 'process_id' => $this->process->id]);
    $this->assertDatabaseHas('processes', ['id' => $this->process->id]);
    expect(Operation::query()->where('kind', 'database_server.destroy')->exists())->toBeFalse()
        ->and(Activity::query()->where('command', 'database:server:destroy')->exists())->toBeFalse();
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});

it('refuses HTTP and CLI deletes when PHP cannot pass them to Rust', function (string $families, string $excluded, array $headers): void {
    config([
        'orbit.rust_families' => $families, 'orbit.rust_excluded_operations' => $excluded,
        'orbit.rust_socket' => '/test/database.sock',
    ]);
    Http::fake();

    $this->deleteJson($this->path, headers: $headers)
        ->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');

    Http::assertNothingSent();
})->with([
    'HTTP without family' => ['', '', []],
    'CLI with operation excluded' => ['database_server', 'database_server.destroy', ['X-Orbit-Client' => 'cli']],
]);

it('passes the Rust executor refusal through to HTTP without recording a PHP fallback', function (): void {
    config(['orbit.rust_families' => 'database_server', 'orbit.rust_socket' => '/test/database.sock']);
    Http::fake(fn () => Http::response(['error' => ['code' => 'database.executor_unavailable']], 409));

    $this->deleteJson($this->path)->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');

    Http::assertSent(fn (Request $request): bool => $request->method() === 'DELETE' && str_ends_with($request->url(), $this->path));
});

it('refuses an MCP destroy when the family is unselected', function (): void {
    config(['app.url' => 'https://gateway.orbit', 'orbit.rust_families' => '']);
    Http::fake();

    $reply = $this->postJson('https://gateway.orbit/mcp', [
        'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => ['name' => 'database-server-destroy', 'arguments' => ['database_server' => $this->server->slug]],
    ])->assertOk()->assertJsonPath('result.isError', true);

    expect(json_decode((string) $reply->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR))
        ->toHaveKey('error.code', 'database.executor_unavailable');
    Http::assertNothingSent();
});
