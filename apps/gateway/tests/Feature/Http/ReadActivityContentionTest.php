<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\GatewayRelease;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Database\QueryException;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Log\Events\MessageLogged;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use Tests\Support\MigratedDatabaseCopy;
use Tests\Support\TestDatabaseEnvironment;
use Tests\Support\TestDatabaseGuard;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->originalDatabase = getenv(TestDatabaseEnvironment::AllocatedDatabaseVariable);
    $this->database = tempnam(sys_get_temp_dir(), TestDatabaseEnvironment::AllocatedDatabasePrefix);
    MigratedDatabaseCopy::write($this->database);
    putenv(TestDatabaseEnvironment::AllocatedDatabaseVariable.'='.$this->database);
    config(['database.connections.sqlite.database' => $this->database, 'database.connections.sqlite.busy_timeout' => 25]);
    TestDatabaseGuard::assertSafe(app());
    DB::purge('sqlite');

    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.1',
        'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    Http::preventStrayRequests();

    GatewayRelease::query()->forceCreate(['id' => 41, 'trigger' => 'manual', 'outcome' => 'verified', 'phases' => [], 'duration_ms' => 0]);
    Operation::query()->forceCreate([
        'id' => 42, 'kind' => 'fleet.rollout', 'target_type' => 'fleet', 'target_id' => 1, 'node_id' => $gateway->id,
        'status' => 'succeeded', 'input' => [], 'result' => ['outcome' => 'succeeded'],
    ]);
});

afterEach(function (): void {
    config(['database.connections.sqlite.database' => ':memory:']);
    DB::purge('sqlite');
    File::delete([$this->database, $this->database.'-wal', $this->database.'-shm']);
    putenv(TestDatabaseEnvironment::AllocatedDatabaseVariable.($this->originalDatabase === false ? '' : '='.$this->originalDatabase));
});

it('preserves the original read response when a writer blocks the Activity insert', function (
    string $method, string $command, array $parameters, int $status, ?string $jsonPath, mixed $value, array $server = [],
): void {
    $warnings = [];
    Log::listen(static function (MessageLogged $event) use (&$warnings): void {
        if ($event->level === 'warning' && $event->message === 'Read Activity could not be saved.') {
            $warnings[] = $event->context;
        }
    });
    $requestId = (string) Str::uuid();
    $url = route($command, $parameters, absolute: false);
    $read = fn (string $id) => $this->call($method, $url, server: [...$server, 'HTTP_ACCEPT' => 'application/json', 'HTTP_X_ORBIT_REQUEST_ID' => $id]);

    $writer = new PDO('sqlite:'.$this->database);
    $writer->exec('BEGIN IMMEDIATE');
    try {
        $response = $read($requestId);
    } finally {
        $writer->exec('ROLLBACK');
    }

    $response->assertStatus($status)->assertHeader('X-Orbit-Request-Id', $requestId);
    if ($jsonPath !== null) {
        $response->assertJsonPath($jsonPath, $value);
    }
    expect($warnings)->toBe([['request_id' => $requestId, 'route' => $command, 'error_class' => QueryException::class]])
        ->and(Activity::query()->where('request_id', $requestId)->exists())->toBeFalse();

    // Let the next read pass sampling and verify it can still write an Activity after the lock clears.
    $this->travel(61)->seconds();
    $nextRequestId = (string) Str::uuid();
    $read($nextRequestId)->assertStatus($status);
    expect(Activity::query()->where('request_id', $nextRequestId)->sole()->status)->toBe($status < 400 ? 'succeeded' : 'failed');
})->with([
    'release show' => ['GET', 'gateway:release:show', ['release' => 41], 200, 'data.id', 41],
    'missing release' => ['GET', 'gateway:release:show', ['release' => 999999], 404, 'error.code', 'gateway.release_not_found'],
    'CI runners' => ['GET', 'ci:runners', [], 200, 'data.window_hours', 48],
    'extension list' => ['GET', 'extension:list', [], 200, 'data.documents', false],
    'operation list' => ['GET', 'operation:list', [], 200, 'data.0.id', 42],
    'operation show' => ['GET', 'operation:show', ['operation' => 42], 200, 'data.id', 42],
    'realtime show' => ['GET', 'realtime:show', [], 200, 'data.channel', 'orbit'],
    'HEAD' => ['HEAD', 'realtime:show', [], 200, null, null],
    'oversized read' => ['GET', 'extension:list', [], 413, 'error.code', 'http.413', ['ORBIT_BODY_TOO_LARGE' => '1']],
]);

it('still refuses a mutating request when its initial Activity insert is blocked', function (): void {
    $writer = new PDO('sqlite:'.$this->database);
    $writer->exec('BEGIN IMMEDIATE');
    try {
        $this->postJson(route('operation:cancel', ['operation' => 42], absolute: false))
            ->assertInternalServerError()->assertJsonPath('error.code', 'gateway.unhandled');
    } finally {
        $writer->exec('ROLLBACK');
    }
});
