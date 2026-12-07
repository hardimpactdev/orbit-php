<?php

declare(strict_types=1);

use App\Domain\DatabaseServers\DatabaseDestroySafety;
use App\Domain\Doctor\DoctorFamily;
use App\Domain\Doctor\FactDoctor;
use App\Domain\Engine\Engine;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Middleware\RecordCommandActivity;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\Engine\RustFirewallStarts;
use App\Infrastructure\Processes\CommandDeadline;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Activity;
use App\Models\Cluster;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\FirewallRule;
use App\Models\Node;
use App\Models\Operation;
use GuzzleHttp\Promise\PromiseInterface;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Route;
use Symfony\Component\HttpFoundation\File\UploadedFile;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
    ]));
    $this->caller = $node('caller', '10.44.0.9');
    $this->target = $node('target', '10.44.0.2');
    $this->caller->accessibleNodes()->attach($this->target);
    $this->withServerVariables(['REMOTE_ADDR' => $this->caller->wireguard_ip]);
    $this->allow = '/api/v1/nodes/'.$this->target->id.'/firewall-rules/allow';
});

it('serves Process reads in PHP with the Process family enabled', function (): void {
    config(['orbit.rust_families' => 'process', 'orbit.rust_socket' => '/test/process.sock']);
    Http::fake();

    $this->getJson('/api/v1/processes')->assertOk()->assertJsonPath('data', []);

    Http::assertNothingSent();
});

it('holds the broadcast drain until the forwarded response completes', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock', 'orbit.rust_direct_broadcast' => true]);
    $responseLock = config()->string('orbit.home').'/rust-broadcast-response.lock';
    Http::fake(function () use ($responseLock): PromiseInterface {
        $drain = fopen($responseLock, 'r');
        if ($drain === false) {
            throw new RuntimeException('Rust broadcast response lock is missing.');
        }
        try {
            expect(flock($drain, LOCK_EX | LOCK_NB))->toBeFalse();
        } finally {
            fclose($drain);
        }
        expect(DB::table('rust_broadcast_outbox')->pluck('event')->all())->toBe([]);

        return Http::response(['data' => ['id' => 77]], 202);
    });

    $this->postJson($this->allow, ['port' => '9001'])->assertAccepted();
    $drain = fopen($responseLock, 'r');
    if ($drain === false) {
        throw new RuntimeException('Rust broadcast response lock is missing.');
    }
    try {
        expect(flock($drain, LOCK_EX | LOCK_NB))->toBeTrue();
    } finally {
        fclose($drain);
    }
    expect(DB::table('rust_broadcast_outbox')->orderBy('id')->pluck('event')->all())
        ->toBe([]);
});

it('serves firewall reads in PHP regardless of the switch', function (): void {
    Http::fake();
    expect(config('orbit.rust_families'))->toBe('');
    $url = '/api/v1/firewall-rules?node='.$this->target->id;
    $this->getJson($url)->assertOk()->assertJsonPath('data.0.node_id', $this->target->id);
    Http::assertNothingSent();

    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    $this->getJson($url)->assertOk();
    config(['orbit.rust_families' => '']);
    $this->getJson($url)->assertOk()->assertJsonPath('data.0.node_id', $this->target->id);
    Http::assertNothingSent();
});

it('keeps Tool and Cluster requests on the public Gateway admission path', function (): void {
    config([
        'orbit.rust_families' => 'tool,cluster',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    Http::fake();

    $this->getJson('/api/v1/tools?node_id='.$this->target->id)->assertOk();
    $this->getJson('/api/v1/clusters')->assertOk();
    $this->postJson('/api/v1/tools', [])->assertUnprocessable();
    $cluster = Cluster::query()->create(['name' => 'dev']);
    $router = '/api/v1/clusters/'.$cluster->id.'/router/'.$this->target->id;
    $this->putJson($router)->assertConflict()->assertJsonPath('error.code', 'cluster.router_node_invalid');
    $this->caller->accessibleNodes()->detach($this->target);
    $this->putJson($router)->assertForbidden();
    Http::assertNothingSent();
});

it('keeps node add on PHP when the Node family is enabled', function (): void {
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['orbit.rust_families' => 'node', 'orbit.rust_socket' => '/test/node.sock']);
    Http::fake();

    $this->postJson('/api/v1/nodes', [])->assertUnprocessable();

    Http::assertNothingSent();
});

it('forwards the encoded target, raw body and original peer and leaves Activity to Rust', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    $id = '11111111-2222-4333-8444-555555555555';
    $json = '{ "port": "9001", "label": "untrimmed  " }';
    Http::fake(fn () => Http::response(['data' => ['id' => 77], 'meta' => ['request_id' => $id]], 202,
        ['X-Orbit-Spike-Handler' => 'private', 'X-Orbit-Request-Id' => $id]));

    $this->call('POST', $this->allow.'?test=a%2Bb&test=c', server: [
        'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json',
        'HTTP_X_ORBIT_INGRESS_PEER' => '10.44.0.33', 'HTTP_X_FORWARDED_FOR' => '10.44.0.34',
        'HTTP_X_ORBIT_INGRESS_FINGERPRINT' => str_repeat('f', 64),
        'HTTP_AUTHORIZATION' => 'unused', 'HTTP_IDEMPOTENCY_KEY' => 'repeat.1', 'HTTP_X_ORBIT_REQUEST_ID' => $id,
    ], content: $json)->assertAccepted()->assertHeader('X-Orbit-Request-Id', $id)
        ->assertHeaderMissing('X-Orbit-Spike-Handler')->assertJsonPath('data.id', 77);

    Http::assertSent(fn (Request $request): bool => $request->method() === 'POST'
        && $request->url() === 'http://127.0.0.1'.$this->allow.'?test=a%2Bb&test=c'
        && $request->body() === $json
        && $request->hasHeader('Idempotency-Key', 'repeat.1')
        && ! $request->hasHeader('X-Orbit-Ingress-Fingerprint')
        && $request->hasHeader('X-Orbit-Request-Id', $id)
        && $request->header('X-Orbit-Ingress-Peer') === [$this->caller->wireguard_ip]
        && ! $request->hasHeader('Authorization') && ! $request->hasHeader('X-Forwarded-For'));
    expect(Activity::query()->where('command', 'firewall:allow')->count())->toBe(0);
});

it('passes WebSocket admission through without furnishing private admission fields', function (string $method, string $path, string $body): void {
    config(['orbit.rust_families' => 'websocket', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 77]], 202));

    $this->call($method, $path, server: [
        'CONTENT_TYPE' => 'application/json',
        'HTTP_IDEMPOTENCY_KEY' => 'repeat.1',
        'HTTP_X_ORBIT_INGRESS_FINGERPRINT' => str_repeat('f', 64),
    ], content: $body)->assertAccepted()->assertJsonPath('data.id', 77);

    Http::assertSent(fn (Request $request): bool => $request->method() === $method
        && $request->url() === 'http://127.0.0.1'.$path
        && $request->body() === $body
        && $request->hasHeader('Idempotency-Key', 'repeat.1')
        && ! $request->hasHeader('X-Orbit-Ingress-Fingerprint')
        && $request->header('X-Orbit-Ingress-Peer') === [$this->caller->wireguard_ip]);
    expect(Activity::query()->whereIn('command', ['websocket:sync', 'websocket:app:destroy', 'websocket:app:create', 'websocket:app:rotate'])->count())->toBe(0);
})->with([
    ['POST', '/api/v1/websocket-sync', ''],
    ['DELETE', '/api/v1/websocket-apps/test-app', ''],
    ['POST', '/api/v1/websocket-apps', '{ "name": "test-app" }'],
    ['POST', '/api/v1/websocket-apps/test-app/rotate', '{}'],
]);

it('records a WebSocket listener outage and admits the same request after switching back to PHP', function (): void {
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['orbit.rust_families' => 'websocket', 'orbit.rust_socket' => '/test/backend.sock']);
    $headers = ['Idempotency-Key' => 'switchback'];

    $this->postJson('/api/v1/websocket-sync', [], $headers)->assertServiceUnavailable()
        ->assertJsonPath('error.code', 'websocket.gateway_unavailable');
    expect(Operation::query()->where('kind', 'websocket.sync')->count())->toBe(0);
    $activity = Activity::query()->where('command', 'websocket:sync')->sole();
    expect($activity->error_code)->toBe('websocket.gateway_unavailable');

    config(['orbit.rust_families' => '']);
    $this->postJson('/api/v1/websocket-sync', [], $headers)->assertAccepted()
        ->assertJsonPath('data.kind', 'websocket.sync');
    expect(Operation::query()->where('kind', 'websocket.sync')->count())->toBe(1)
        ->and(Activity::query()->where('command', 'websocket:sync')->count())->toBe(2);
});

it('forwards a selected operation that opted out of Activity before PHP checks its peer', function (): void {
    Route::getRoutes()->getByName('firewall:allow')->withoutMiddleware(RecordCommandActivity::class);
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['error' => ['code' => 'peer.identity_unknown']], 403));

    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.199'])
        ->postJson($this->allow, ['port' => '9001'])->assertForbidden()->assertJsonPath('error.code', 'peer.identity_unknown');

    Http::assertSent(fn (Request $request): bool => $request->header('X-Orbit-Ingress-Peer') === ['10.44.0.199']);
    expect(Activity::query()->where('command', 'firewall:allow')->count())->toBe(0);
});

it('returns a socket outage without writing Activity for a route that opted out', function (): void {
    Route::getRoutes()->getByName('firewall:allow')->withoutMiddleware(RecordCommandActivity::class);
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);

    $this->postJson($this->allow, ['port' => '9001'])->assertServiceUnavailable()
        ->assertJsonPath('error.code', 'firewall.gateway_unavailable');

    expect(Operation::query()->count())->toBe(0)
        ->and(Activity::query()->where('command', 'firewall:allow')->count())->toBe(0);
});

it('forwards Project maintenance operations and keeps Project reads on PHP', function (): void {
    config(['orbit.rust_families' => 'project', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 77]], 202));

    foreach (['inspect', 'routine'] as $action) {
        $path = '/api/v1/projects/901/maintenance/'.$action;
        $this->postJson($path, [], ['Idempotency-Key' => 'project-retry'])
            ->assertAccepted()->assertJsonPath('data.id', 77);
        Http::assertSent(fn (Request $request): bool => str_ends_with($request->url(), $path)
            && $request->hasHeader('Idempotency-Key', 'project-retry')
            && ! $request->hasHeader('X-Orbit-Ingress-Fingerprint'));
    }
    $this->getJson('/api/v1/projects/901')->assertNotFound();
    Http::assertSentCount(2);
});

it('passes the mail admission deadline to Rust and waits for the worker result', function (): void {
    config(['orbit.rust_families' => 'instance', 'orbit.rust_socket' => '/test/backend.sock']);
    $deadline = new CommandDeadline(static fn (): float => 0.0);
    $this->app->instance(CommandDeadline::class, $deadline);
    $before = microtime(true);
    Http::fake(function (Request $request, array $options) use ($before): PromiseInterface {
        $cutoff = (int) ($request->header('X-Orbit-Admission-Deadline-Ms')[0] ?? 0);
        expect($cutoff)->toBeGreaterThan($before * 1000)
            ->and($cutoff)->toBeLessThanOrEqual((microtime(true) + 2.75) * 1000)
            ->and($options['timeout'])->toBe(33.0)
            ->and($options['connect_timeout'])->toBe(1);

        return Http::response(['data' => ['id' => 77]], 202);
    });

    $deadline->within(3, fn () => $this->postJson('/api/v1/instances/12/mail', [], [
        'X-Orbit-Admission-Deadline-Ms' => '1',
    ])->assertAccepted()->assertJsonPath('data.id', 77));
    Http::assertSentCount(1);
});

it('returns the usual unavailable response at the credential admission transport timeout', function (): void {
    config(['orbit.rust_families' => 'instance', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(function (Request $request, array $options): PromiseInterface {
        expect($options['timeout'])->toBe(45.0);

        return Http::failedConnection('cURL error 28: Operation timed out')($request);
    });

    $this->postJson('/api/v1/instances/12/mail')->assertServiceUnavailable()
        ->assertJsonPath('error.code', 'instance.gateway_unavailable');
});

it('sets the Project merge admission cutoff from the remaining relay budget', function (): void {
    config(['orbit.rust_families' => 'project', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 77]], 202));
    $deadline = app(CommandDeadline::class);
    $before = microtime(true);
    $deadline->within(3, fn () => $this->postJson('/api/v1/projects/901/pr-merge', [], [
        'Idempotency-Key' => 'merge-cutoff', 'X-Orbit-Merge-Deadline-Ms' => '1',
    ])->assertAccepted());

    Http::assertSent(function (Request $request) use ($before): bool {
        $cutoff = (int) ($request->header('X-Orbit-Merge-Deadline-Ms')[0] ?? 0);

        return $cutoff > $before * 1000 && $cutoff <= (microtime(true) + 2.75) * 1000;
    });
});

it('records Conn body rejections that happen before the Rust route runs', function (string $path): void {
    config(['orbit.rust_families' => 'conn', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fakeSequence()->push([], 413)->push([], 413, ['X-Orbit-Request-Id' => 'handled']);
    $this->postJson($path)->assertStatus(413);
    $this->postJson($path)->assertStatus(413);

    $activity = Activity::query()->sole();
    expect($activity->status)->toBe('failed')->and($activity->error_code)->toBe('http.413');
})->with(['/api/v1/conn/projects/901/instances', '/api/v1/conn/instances/12/destroy', '/api/v1/conn/environments/dev/renew']);

it('preserves Conn query and body and caps the private worker deadline', function (string $path): void {
    config(['orbit.rust_families' => 'conn', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response([], 202));
    $before = microtime(true);
    app(CommandDeadline::class)->within(3, fn () => $this->postJson($path.'?name=query', ['name' => 'body'], [
        'X-Orbit-Admission-Deadline-Ms' => '1',
    ])->assertAccepted());

    Http::assertSent(function (Request $request) use ($before, $path): bool {
        $cutoff = (int) ($request->header('X-Orbit-Admission-Deadline-Ms')[0] ?? 0);

        return $cutoff > $before * 1000 && $cutoff <= (microtime(true) + 2.75) * 1000
            && str_ends_with($request->url(), $path.'?name=query') && $request->body() === '{"name":"body"}';
    });
})->with(['/api/v1/conn/projects/901/instances', '/api/v1/conn/instances/12/destroy', '/api/v1/conn/environments/dev/renew']);

it('forwards held-session acquisition without PHP reading the credentials', function (): void {
    config(['orbit.rust_families' => 'conn', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => ['pairing_id' => 77]], 200, ['Cache-Control' => 'no-store']));

    $this->getJson('/api/v1/conn/environments/dev/session?view=thread', ['Idempotency-Key' => 'ignored'])
        ->assertOk()->assertHeader('Cache-Control', 'no-store, private')->assertJsonPath('data.pairing_id', 77);

    Http::assertSent(fn (Request $request): bool => $request->method() === 'GET'
        && str_ends_with($request->url(), '/api/v1/conn/environments/dev/session?view=thread')
        && $request->header('X-Orbit-Ingress-Peer') === [$this->caller->wireguard_ip]
        && ! $request->hasHeader('X-Orbit-Ingress-Fingerprint'));
    expect(Activity::query()->where('command', 'conn:environment:session')->count())->toBe(0);
});

it('passes form bytes and query independently', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => []]));
    $this->call('POST', $this->allow.'?port=9090&source=ignored', server: [
        'CONTENT_TYPE' => 'application/x-www-form-urlencoded', 'HTTP_IDEMPOTENCY_KEY' => 'form-retry',
    ], content: 'source=any&label=+++')->assertOk();

    Http::assertSent(fn (Request $request): bool => $request->body() === 'source=any&label=+++'
        && str_ends_with($request->url(), '?port=9090&source=ignored')
        && $request->hasHeader('Content-Type', 'application/x-www-form-urlencoded')
        && ! $request->hasHeader('X-Orbit-Ingress-Fingerprint'));
});

it('preserves the original media type and raw bytes', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['data' => []]));
    $this->call('POST', $this->allow, server: [
        'CONTENT_TYPE' => 'text/plain', 'HTTP_X_ORBIT_INGRESS_FINGERPRINT' => str_repeat('f', 64),
    ], content: '{"port":"9090"}')->assertOk();
    Http::assertSent(fn (Request $request): bool => $request->body() === '{"port":"9090"}' && $request->hasHeader('Content-Type', 'text/plain'));
});

it('preserves backend error codes without a second Activity', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['error' => ['code' => 'firewall.platform_unsupported', 'message' => 'Linux required.', 'details' => (object) []]], 422));
    $this->postJson($this->allow, ['port' => '9001'])->assertUnprocessable()
        ->assertJsonPath('error.code', 'firewall.platform_unsupported');
    expect(Activity::query()->where('command', 'firewall:allow')->count())->toBe(0);
});

it('announces the cached desired CLI version on PHP firewall reads', function (): void {
    $peer = json_decode(file_get_contents(base_path('../../packages/php-sdk/fixtures/gateway/gateway-status/peer.json')), true, flags: JSON_THROW_ON_ERROR)['body']['data'];
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock', 'app.version' => $peer['version']]);
    app()->instance(AgentDelivery::class, new AgentDelivery(resource_path('agent/frozen-manifest.json'), '/unused'));
    Cache::put('orbit:desired-fleet-state:v1:'.hash('sha256', $peer['version']), $peer['desired_fleet_state']);
    Http::fake(fn () => Http::response(['data' => []]));

    $this->getJson('/api/v1/firewall-rules', ['X-Orbit-Client-Version' => '0.1.0'])->assertOk()
        ->assertHeader('X-Orbit-Cli-Version', $peer['desired_fleet_state']['cli']['version']);
    Http::assertNothingSent();
});

it('announces the cached desired CLI version after a firewall write passes Rust access checks', function (): void {
    $peer = json_decode(file_get_contents(base_path('../../packages/php-sdk/fixtures/gateway/gateway-status/peer.json')), true, flags: JSON_THROW_ON_ERROR)['body']['data'];
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock', 'app.version' => $peer['version']]);
    app()->instance(AgentDelivery::class, new AgentDelivery(resource_path('agent/frozen-manifest.json'), '/unused'));
    $cacheKey = 'orbit:desired-fleet-state:v1:'.hash('sha256', $peer['version']);
    Cache::put($cacheKey, $peer['desired_fleet_state']);
    Http::fake(['*' => Http::sequence()
        ->push(['data' => []], 202)
        ->push(['error' => ['code' => 'peer.identity_unknown']], 403)
        ->push(['data' => []], 202)
        ->push(['data' => []], 202)]);

    $headers = ['X-Orbit-Client-Version' => '0.1.0'];
    $this->postJson($this->allow, ['port' => '9001'], $headers)->assertAccepted()
        ->assertHeader('X-Orbit-Cli-Version', $peer['desired_fleet_state']['cli']['version']);
    $this->postJson($this->allow, ['port' => '9001'], $headers)->assertForbidden()
        ->assertHeaderMissing('X-Orbit-Cli-Version');
    $this->postJson($this->allow, ['port' => '9001'])->assertAccepted()
        ->assertHeaderMissing('X-Orbit-Cli-Version');
    Cache::forget($cacheKey);
    $this->postJson($this->allow, ['port' => '9001'], $headers)->assertAccepted()
        ->assertHeaderMissing('X-Orbit-Cli-Version');
});

it('answers an offline selected family without admitting the write through PHP', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    $id = '11111111-2222-4333-8444-555555555555';
    $this->postJson($this->allow, ['port' => '9001'], ['X-Orbit-Request-Id' => $id])->assertServiceUnavailable()
        ->assertHeader('X-Orbit-Request-Id', $id)
        ->assertJsonPath('error.code', 'firewall.gateway_unavailable');
    $activity = Activity::query()->where('command', 'firewall:allow')->sole();
    expect(Operation::query()->count())->toBe(0)
        ->and(FirewallRule::query()->count())->toBe(0)
        ->and($activity->request_id)->toBe($id)
        ->and($activity->status)->toBe('failed')
        ->and($activity->error_code)->toBe('firewall.gateway_unavailable')
        ->and($activity->target_node_id)->toBe($this->target->id);
});

it('settles the one Activity Rust committed before losing the response after dispatch', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    $id = '11111111-2222-4333-8444-555555555555';
    Http::fake(static function () use ($id): never {
        DB::table('activity_log')->insert([
            'log_name' => 'commands', 'event' => 'command', 'description' => 'firewall:allow', 'command' => 'firewall:allow',
            'request_id' => $id, 'status' => 'running', 'created_at' => now(), 'updated_at' => now(),
        ]);

        throw new ConnectionException('upstream response timed out');
    });
    $this->postJson($this->allow, ['port' => '9001'], ['Idempotency-Key' => 'ambiguous-outcome', 'X-Orbit-Request-Id' => $id])
        ->assertServiceUnavailable()->assertHeader('X-Orbit-Request-Id', $id)->assertJsonPath('error.code', 'firewall.gateway_unavailable');

    $this->artisan('orbit:activity-finalize-interrupted')->assertSuccessful();
    $activity = Activity::query()->where('command', 'firewall:allow')->sole();
    expect($activity->status)->toBe('running');

    $this->travel(config()->integer('orbit.activity_interrupted_after') + 1)->seconds();
    $this->artisan('orbit:activity-finalize-interrupted')->assertSuccessful();
    expect(Activity::query()->where('request_id', $id)->sole()->id)->toBe($activity->id)
        ->and($activity->refresh()->status)->toBe('failed')
        ->and($activity->error_code)->toBe('activity.interrupted')
        ->and(Operation::query()->count())->toBe(0)
        ->and(FirewallRule::query()->count())->toBe(0);
});

it('serves an excluded operation through PHP inside an enabled family', function (): void {
    config([
        'orbit.rust_families' => ' route, firewall ',
        'orbit.rust_socket' => '/test/backend.sock',
        'orbit.rust_excluded_operations' => ' firewall.allow ',
    ]);
    Http::fake(fn () => Http::response(['data' => ['served_by' => 'rust']]));

    $this->postJson($this->allow, [])->assertUnprocessable()
        ->assertJsonPath('error.code', 'validation.failed');
    Http::assertNothingSent();

    $this->getJson('/api/v1/firewall-rules')->assertOk();
    Http::assertNothingSent();
});

it('forwards original peer identity through either MCP tool dispatcher', function (string $endpoint): void {
    config(['app.url' => 'https://gateway.orbit', 'orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response(['error' => ['code' => 'validation.failed', 'message' => 'Invalid.', 'details' => []]], 422));
    $call = ['name' => 'firewall-allow', 'arguments' => ['node' => $this->target->id, 'port' => '9001']];
    $this->postJson('https://gateway.orbit'.$endpoint, [
        'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
        'params' => $endpoint === '/mcp' ? $call : ['name' => 'execute_tools', 'arguments' => ['calls' => [$call]]],
    ], ['X-Orbit-Ingress-Peer' => '10.44.0.33'])->assertOk();

    Http::assertSentCount(1);
    Http::assertSent(fn (Request $request): bool => str_ends_with($request->url(), $this->allow)
        && $request->header('X-Orbit-Ingress-Peer') === [$this->caller->wireguard_ip]
        && $request->hasHeader('X-Orbit-Client', 'mcp'));
})->with(['/mcp', '/mcp/search']);

it('keeps the original Swamp start durable when the PHP queue rejects the enqueue', function (): void {
    $operation = Operation::query()->create(['kind' => 'firewall.allow', 'target_type' => 'node_firewall',
        'target_id' => $this->target->id, 'node_id' => $this->target->id, 'input' => [], 'status' => 'queued', 'triggered_by' => 'operator']);
    $starts = DB::table('rust_firewall_starts');
    $starts->insert(['operation_id' => $operation->id]);
    Bus::shouldReceive('dispatch')->once()->andThrow(new RuntimeException('queue offline'));
    expect(fn () => app(RustFirewallStarts::class)->dispatch())->toThrow(RuntimeException::class, 'queue offline');
    expect($starts->value('operation_id'))->toBe($operation->id);
    Bus::fake();
    app(RustFirewallStarts::class)->dispatch();
    app(RustFirewallStarts::class)->dispatch();
    Bus::assertDispatched(StartAdmittedSwampRun::class, fn ($job): bool => $job->operationId === $operation->id);
    Bus::assertDispatchedTimes(StartAdmittedSwampRun::class, 1);
    expect($starts->count())->toBe(0);
});

it('routes an enabled node family only after peer access and leaves other families on PHP', function (): void {
    config(['orbit.rust_families' => 'node', 'orbit.rust_socket' => '/test/node.sock']);
    Http::fake(fn () => Http::response(['data' => ['served_by' => 'node-socket']]));
    $url = '/api/v1/nodes/'.$this->target->id;

    $this->getJson($url)->assertOk()->assertJsonPath('data.served_by', 'node-socket');
    $this->getJson('/api/v1/firewall-rules?node='.$this->target->id)->assertOk()
        ->assertJsonPath('data.0.node_id', $this->target->id);

    $this->caller->accessibleNodes()->detach($this->target);
    $this->getJson($url)->assertForbidden();
    Http::assertSentCount(1);
    Http::assertSent(fn (Request $request): bool => $request->url() === 'http://127.0.0.1'.$url);
});

it('keeps the receipt fence for Rust-owned database mutations', function (string $kind): void {
    $removal = new Operation;
    $removal->forceFill(['id' => 1, 'kind' => $kind, 'state' => ['engine' => ['owner' => 'rust']]]);
    expect(Engine::requiresReceipt($removal))->toBeTrue();

    $removal->forceFill(['state' => []]);
    expect(Engine::requiresReceipt($removal))->toBeFalse();
})->with(['database.create', 'database.destroy', 'database.import', 'database_server.destroy', 'database_server.create', 'database_user.create']);

it('forwards managed creates and direct registrations through the same public route', function (array $body): void {
    config(['orbit.rust_families' => 'database', 'orbit.rust_socket' => '/test/database.sock']);
    Http::fake(fn () => Http::response(['data' => ['kind' => 'database.create']], 202));
    $url = '/api/v1/database-connections';
    $this->postJson($url, $body, ['Idempotency-Key' => 'create-connection'])
        ->assertAccepted()->assertJsonPath('data.kind', 'database.create');
    Http::assertSent(fn (Request $request): bool => $request->url() === 'http://127.0.0.1'.$url
        && $request->data() === $body && $request->hasHeader('Idempotency-Key', 'create-connection')
        && $request->hasHeader('X-Orbit-Ingress-Peer', $this->caller->wireguard_ip));
})->with([
    [['slug' => 'sample', 'server' => 'postgres', 'locale' => 'C']],
    [['slug' => 'cache', 'server' => 'valkey', 'patterns' => ['sample:*'], 'allow' => ['get']]],
    [['slug' => 'local', 'driver' => 'sqlite', 'path' => '/tmp/local.sqlite']],
]);

it('preserves a database creation hold after an ambiguous terminal result', function (): void {
    $operation = Operation::query()->create([
        'kind' => 'database.create', 'target_type' => 'database_server', 'target_id' => 72,
        'node_id' => $this->target->id, 'status' => 'failed', 'lock_key' => 'database_server:72',
        'triggered_by' => 'operator', 'input' => [],
        'state' => ['engine' => ['owner' => 'rust', 'hold_resource' => true]],
    ]);
    $safety = app(DatabaseDestroySafety::class);
    expect(fn () => $safety->assertNoRustMutation(72))->toThrow(ResourceOperationException::class, 'Another Operation owns this target.');
    $operation->update(['status' => 'running', 'state' => ['engine' => ['owner' => 'rust']]]);
    expect(fn () => $safety->assertNoRustMutation(72))->toThrow(ResourceOperationException::class, 'Another Operation owns this target.');
    $operation->update(['status' => 'failed', 'lock_key' => null]);
    $safety->assertNoRustMutation(72);
});

it('reports a held MySQL write fence and releases it after a trusted drain result', function (string $result, bool $confirm): void {
    config(['orbit.rust_engine_socket' => '/test/worker.sock']);
    Http::fakeSequence('http://127.0.0.1/engine/bus')
        ->push(['state' => 'visible'])->push(['state' => 'login_unavailable'])->push(['state' => $result]);
    $uuid = '8a450e76-b2e1-4d3e-80f3-13c65245620e';
    $operation = Operation::query()->create([
        'kind' => 'database.write', 'target_type' => 'database_connection', 'target_id' => 81,
        'node_id' => $this->target->id, 'status' => 'failed', 'lock_key' => 'database_server:72',
        'triggered_by' => 'operator', 'input' => ['driver' => 'mysql'], 'error_code' => 'database.write_outcome_unknown',
        'state' => ['engine' => ['owner' => 'rust', 'hold_resource' => true,
            'write_session' => ['id' => 81, 'server' => ['uuid' => $uuid]]]],
    ]);
    $report = fn () => app(FactDoctor::class)->report([$this->target], [DoctorFamily::DatabaseServer])->nodes[0]->families[0];
    expect($report()->issues[0]->code)->toBe('database_server.write_fence_held');
    expect($report()->issues[0]->resourceId)->toBe($operation->id);
    expect($report()->issues[0]->summary)->toContain('connection 81')->toContain($uuid);
    $this->artisan('database:release-write-fence', ['operation' => (string) $operation->id, '--confirm-stopped' => true])->assertFailed();
    $this->artisan('database:release-write-fence', ['operation' => (string) $operation->id])->assertFailed();
    expect($operation->fresh()->lock_key)->toBe('database_server:72');

    $this->artisan('database:release-write-fence', ['operation' => (string) $operation->id, '--confirm-stopped' => $confirm])->assertSuccessful();
    expect($operation->fresh()->lock_key)->toBeNull();
    expect($report()->issues)->toBe([]);
    $activity = Activity::query()->where('command', 'database:release-write-fence')->sole();
    expect($activity->subject_id)->toBe($operation->id)
        ->and($activity->properties?->get('operator'))->toBeString()
        ->and($activity->properties?->get('drain'))->toBe($result);
})->with([['stopped', false], ['login_unavailable', true]]);

it('protects a foreign name in a Rust create reservation', function (): void {
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $server = DatabaseServer::query()->create([
        'slug' => 'isolated', 'driver' => 'pgsql', 'node_id' => $this->target->id,
        'tag' => '18', 'status' => 'active', 'port' => 5432, 'root_password' => 'test-credential',
    ]);
    $connection = DatabaseConnection::query()->create([
        'slug' => 'foreign', 'driver' => 'pgsql', 'database_server_id' => $server->id,
        'database' => 'foreign', 'username' => 'foreign_owner',
    ]);
    $sibling = DatabaseConnection::query()->create([
        'slug' => 'other', 'driver' => 'pgsql', 'database_server_id' => $server->id,
        'database' => 'other', 'username' => 'other_owner',
    ]);
    Operation::query()->create([
        'kind' => 'database.create', 'target_type' => 'database_server', 'target_id' => $server->id,
        'node_id' => $this->target->id, 'status' => 'failed', 'error_code' => 'database.name_conflict',
        'triggered_by' => 'operator', 'input' => ['connection_id' => $connection->id],
        'state' => ['engine' => ['owner' => 'rust']],
    ]);
    $this->deleteJson('/api/v1/database-connections/foreign')
        ->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');
    $this->assertDatabaseHas('database_connections', ['id' => $connection->id]);
    $this->assertDatabaseMissing('operations', ['kind' => 'database.destroy']);
    $safety = app(DatabaseDestroySafety::class);
    $safety->assertAcceptsRemoval($server);
    expect(fn () => $safety->assertOwnsConnection($connection))->toThrow(ResourceOperationException::class);
    $safety->assertOwnsConnection($sibling);
});

it('forwards whole database removal requests and preserves a Rust refusal', function (): void {
    config(['orbit.rust_families' => 'database', 'orbit.rust_socket' => '/test/database.sock']);
    Http::fake(fn () => Http::response(['error' => ['code' => 'database.connection_attached', 'message' => 'Attached.']], 409));
    $path = '/api/v1/database-connections/sample';

    $this->deleteJson($path, headers: ['Idempotency-Key' => 'remove-connection'])
        ->assertConflict()->assertJsonPath('error.code', 'database.connection_attached');

    Http::assertSent(fn (Request $request): bool => $request->url() === 'http://127.0.0.1'.$path
        && $request->hasHeader('Idempotency-Key', 'remove-connection')
        && $request->hasHeader('X-Orbit-Ingress-Peer', $this->caller->wireguard_ip));
});

it('passes database query and import bodies through without narrowing the accepted inputs', function (string $family, string $action, string $body): void {
    config(['orbit.rust_families' => $family, 'orbit.rust_socket' => '/test/database.sock']);
    $url = '/api/v1/database-connections/sample/'.$action;
    Http::fake(fn () => Http::response(['data' => ['id' => 138]], 202));

    $this->call('POST', $url, server: ['CONTENT_TYPE' => 'application/json'], content: $body)->assertAccepted();
    Http::assertSent(fn (Request $request): bool => $request->url() === 'http://127.0.0.1'.$url
        && $request->body() === $body);
    Http::assertSentCount(1);
})->with([
    ['database', 'query', '{ "sql":"SELECT 1", "write":false }'],
    ['database', 'query', '{"sql":"INSERT INTO sample VALUES (1)","write":true}'],
    ['database_import', 'import', '{"file":"/home/orbit/sample.sql.gz"}'],
]);

it('keeps excluded database writes in PHP while forwarding reads to Rust', function (): void {
    config([
        'orbit.rust_families' => 'database',
        'orbit.rust_socket' => '/test/database.sock',
        'orbit.rust_excluded_operations' => 'database.write',
    ]);
    $url = '/api/v1/database-connections/sample/query';
    Http::fake(fn () => Http::response(['data' => ['kind' => 'database.read']], 202));

    $this->postJson($url, ['sql' => 'INSERT INTO sample VALUES (1)', 'write' => true])->assertNotFound();
    Http::assertNothingSent();

    $this->postJson($url, ['sql' => 'SELECT 1'])->assertAccepted()->assertJsonPath('data.kind', 'database.read');
    Http::assertSentCount(1);
});

it('refuses a database read in PHP without the database family and records nothing', function (): void {
    config(['orbit.rust_families' => '', 'orbit.rust_socket' => '/test/database.sock']);
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    Http::fake();
    DatabaseConnection::query()->create(['slug' => 'sample', 'driver' => 'sqlite', 'node_id' => $this->target->id,
        'path' => '/home/orbit/sample/database/database.sqlite']);
    $base = '/api/v1/database-connections/sample';

    $this->getJson($base.'/tables')->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');
    $this->getJson($base.'/schema')->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');
    $this->postJson($base.'/query', ['sql' => 'SELECT 1'])->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');
    $this->postJson($base.'/query', ['sql' => 'DELETE FROM sample'])->assertUnprocessable();

    expect(Operation::query()->count())->toBe(0);
    Http::assertNothingSent();
});

it('refuses SQL writes with no selected Rust route and records nothing', function (string $families, string $socket, string $excluded): void {
    config(['orbit.rust_families' => $families, 'orbit.rust_socket' => $socket, 'orbit.rust_excluded_operations' => $excluded]);
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    DatabaseConnection::query()->create(['slug' => 'sample', 'driver' => 'sqlite', 'node_id' => $this->target->id,
        'path' => '/home/orbit/sample/database.sqlite']);
    Bus::fake([StartAdmittedSwampRun::class]);
    Http::fake();

    $this->postJson('/api/v1/database-connections/sample/query', ['sql' => 'INSERT INTO sample VALUES (1)', 'write' => '1'])
        ->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');

    $mcp = $this->postJson('/mcp', [
        'jsonrpc' => '2.0',
        'id' => 1,
        'method' => 'tools/call',
        'params' => ['name' => 'database-query', 'arguments' => [
            'database_connection' => 'sample',
            'sql' => 'INSERT INTO sample VALUES (1)',
            'write' => true,
        ]],
    ], ['Accept' => 'application/json, text/event-stream'])->assertOk()->assertJsonPath('result.isError', true);
    expect($mcp->getContent())->toContain('database.executor_unavailable');

    expect(Operation::query()->count())->toBe(0);
    expect(DB::table('database_execution_intents')->count())->toBe(0);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    Http::assertNothingSent();
})->with([
    ['', '/test/database.sock', ''],
    ['database', '', ''],
    ['database', '/test/database.sock', 'database.write'],
]);

it('forwards database server creation input unchanged', function (string $driver): void {
    config(['orbit.rust_families' => 'database_server', 'orbit.rust_socket' => '/test/database.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 138]], 202));
    $route = '/api/v1/database-servers';
    $body = ['slug' => 'server-new', 'node_id' => $this->target->id, 'driver' => $driver, 'tag' => 'custom'];
    $this->postJson($route, $body, ['Idempotency-Key' => 'server-create'])
        ->assertAccepted()->assertJsonPath('data.id', 138);
    Http::assertSent(fn (Request $request): bool => $request->url() === 'http://127.0.0.1'.$route
        && $request->data() === $body
        && $request->hasHeader('Idempotency-Key', 'server-create')
        && $request->hasHeader('X-Orbit-Ingress-Peer', $this->caller->wireguard_ip));
})->with(['redis', 'pgsql', 'mysql']);

it('refuses database server create before writes on every PHP fallback route', function (bool $excluded): void {
    config([
        'orbit.rust_families' => $excluded ? 'database_server' : '',
        'orbit.rust_excluded_operations' => $excluded ? 'database_server.create' : '',
        'orbit.rust_socket' => '/test/database.sock',
        'app.url' => 'https://gateway.orbit',
    ]);
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    Http::fake();
    Bus::fake();
    $body = ['slug' => 'server-new', 'node_id' => $this->target->id, 'driver' => 'redis'];
    $this->postJson('/api/v1/database-servers', $body, ['X-Orbit-Client' => 'cli'])
        ->assertConflict()->assertJsonPath('error.code', 'database.executor_unavailable');

    $tool = ['name' => 'database-server-create', 'arguments' => $body];
    foreach (['/mcp', '/mcp/search'] as $endpoint) {
        $params = $endpoint === '/mcp' ? $tool : ['name' => 'execute_tools', 'arguments' => ['calls' => [$tool]]];
        $response = $this->postJson('https://gateway.orbit'.$endpoint, [
            'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call', 'params' => $params,
        ], ['X-Orbit-Ingress-Peer' => $this->caller->wireguard_ip])->assertOk();
        $content = $response->baseResponse instanceof Symfony\Component\HttpFoundation\StreamedResponse
            ? $response->streamedContent() : $response->getContent();
        expect($content)->toContain('database.executor_unavailable');
    }

    expect(DatabaseServer::query()->count())->toBe(0)
        ->and(App\Models\Process::query()->count())->toBe(0)
        ->and(Operation::query()->count())->toBe(0)
        ->and(Activity::query()->where('command', 'database:server:create')->count())->toBe(0);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    Http::assertNothingSent();
})->with([false, true]);

it('serves database server reads in PHP with the Rust socket configured', function (): void {
    config(['orbit.rust_families' => 'database_server', 'orbit.rust_socket' => '/test/valkey.sock']);
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    Http::fake();
    DatabaseServer::query()->create([
        'slug' => 'cache', 'node_id' => $this->target->id, 'driver' => 'redis',
        'tag' => '8.1', 'status' => 'active', 'port' => 6379, 'root_password' => 'test-credential',
    ]);

    $this->getJson('/api/v1/database-servers')->assertOk()->assertJsonPath('data.0.slug', 'cache');
    $this->getJson('/api/v1/database-servers/cache')->assertOk();
    Http::assertNothingSent();
});

it('preserves Rust errors for database server writes', function (string $code, int $status): void {
    config([
        'orbit.rust_families' => 'database_server',
        'orbit.rust_socket' => '/test/valkey.sock',
    ]);
    $this->target->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    Http::fake(fn () => Http::response(['error' => ['code' => $code, 'message' => 'Test reply.']], $status));
    $path = '/api/v1/database-servers';

    $responses = [
        $this->postJson($path, ['slug' => 'cache-new', 'node_id' => $this->target->id, 'driver' => 'redis']),
        $this->patchJson($path.'/missing', ['require_password' => true]),
        $this->deleteJson($path.'/missing'),
    ];

    foreach ($responses as $response) {
        $response->assertStatus($status)->assertJsonPath('error.code', $code);
    }

    Http::assertSentCount(3);
})->with([
    ['database.candidate_scope_unavailable', 409],
    ['database.executor_unavailable', 409],
    ['operation.target_busy', 409],
    ['database.executor_unavailable', 503],
]);

it('refuses multipart at the relay even after PHP consumes the bytes', function (string $body): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake();
    $this->call('POST', $this->allow, server: [
        'CONTENT_TYPE' => 'multipart/form-data; boundary=example', 'CONTENT_LENGTH' => '74',
    ], content: $body)->assertUnprocessable()->assertJsonPath('error.code', 'validation.failed')
        ->assertJsonPath('error.details.body.0', 'The request content type is unsupported.');
    Http::assertNothingSent();
    $activity = Activity::query()->sole();
    expect($activity->command)->toBe('firewall:allow')->and($activity->error_code)->toBe('validation.failed')
        ->and($activity->properties['input'])->toBe([])->and(Operation::query()->exists())->toBeFalse();
})->with(['', "--example\r\nmalformed"]);

it('records a single failed Activity before rejecting a Rust request above the PHP size limit', function (array $server, string $body, array $files, string $code): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake();
    $this->call('POST', $this->allow, files: $files, server: $server, content: $body)
        ->assertStatus(413)->assertJsonPath('error.code', $code);
    Http::assertNothingSent();
    $activity = Activity::query()->sole();
    expect($activity->command)->toBe('firewall:allow')->and($activity->status)->toBe('failed')
        ->and($activity->error_code)->toBe($code)->and($activity->properties['input'])->toBe([])
        ->and(Operation::query()->exists())->toBeFalse();
})->with(function (): Generator {
    $oversize = ini_parse_quantity((string) ini_get('post_max_size')) + 1;
    yield 'declared length' => [['CONTENT_TYPE' => 'application/json', 'CONTENT_LENGTH' => (string) $oversize], '', [], 'http.413'];
    yield 'raw body' => [['CONTENT_TYPE' => 'application/json'], str_repeat(' ', $oversize), [], 'gateway.unhandled'];
    yield 'consumed multipart POST without a length' => [
        ['CONTENT_TYPE' => 'multipart/form-data; boundary=example'], '',
        ['attachments' => [new UploadedFile('', 'upload.bin', error: UPLOAD_ERR_INI_SIZE)]],
        'gateway.unhandled',
    ];
});

it('relays a body above two MiB with the active PHP limit and matched command', function (): void {
    config(['orbit.rust_families' => 'firewall', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake(fn () => Http::response([], 202));
    $body = '{"padding":"'.str_repeat('x', 2 * 1024 * 1024).'"}';
    $this->call('POST', $this->allow, server: [
        'CONTENT_TYPE' => 'application/json',
        'HTTP_X_ORBIT_INGRESS_COMMAND' => 'other',
        'HTTP_X_ORBIT_INGRESS_BODY_LIMIT' => '0',
    ], content: $body)->assertAccepted();
    Http::assertSent(fn (Request $request): bool => $request->body() === $body
        && $request->hasHeader('X-Orbit-Ingress-Command', 'firewall:allow')
        && $request->hasHeader('X-Orbit-Ingress-Body-Limit', (string) ini_parse_quantity((string) ini_get('post_max_size'))));
    expect(Activity::query()->count())->toBe(0);
});

it('checks available PATCH bytes before refusing multipart', function (): void {
    config(['orbit.rust_families' => 'database', 'orbit.rust_socket' => '/test/backend.sock']);
    Http::fake();
    $size = ini_parse_quantity((string) ini_get('post_max_size')) + 1;
    $this->call('PATCH', '/api/v1/database-connections/sample', server: [
        'CONTENT_TYPE' => 'multipart/form-data; boundary=example',
    ], content: str_repeat('x', $size))->assertStatus(413)->assertJsonPath('error.code', 'gateway.unhandled');
    Http::assertNothingSent();
    $activity = Activity::query()->sole();
    expect($activity->command)->toBe('database:update')->and($activity->status)->toBe('failed')
        ->and($activity->error_code)->toBe('gateway.unhandled')->and(Operation::query()->count())->toBe(0);
});
