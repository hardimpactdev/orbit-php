<?php

declare(strict_types=1);

use App\Data\Metrics\MetricsCredentialsData;
use App\Domain\Metrics\MetricsCredentialManager;
use App\Domain\Metrics\MetricsStatusReader;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

function metrics_status_node(string $name, ?string $address, RoleName $role): Node
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => $address,
        'public_ssh_host' => $address ?? '192.0.2.10', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:'.str_repeat('a', 43),
    ]));
    $node->roles()->create(['role' => $role, 'status' => 'active']);

    return $node;
}

function metrics_status_credentials(): void
{
    test()->mock(MetricsCredentialManager::class, fn ($mock) => $mock->shouldReceive('storedCredentials')
        ->andReturn(new MetricsCredentialsData('https://metrics.orbit', 'admin', 'secret')));
}

/** @param list<array{string, string}> $targets Each entry is the instance label and the up value. */
function metrics_status_fake(array $targets, mixed $health = null): void
{
    metrics_status_credentials();
    Http::fake([
        '*/api/health' => $health ?? Http::response(['commit' => 'abc123', 'database' => 'ok', 'version' => '12.1.1']),
        '*/api/datasources' => Http::response([['type' => 'prometheus', 'uid' => 'prom']]),
        '*/api/datasources/proxy/uid/prom/api/v1/query*' => Http::response(['status' => 'success', 'data' => ['resultType' => 'vector', 'result' => array_map(
            static fn (array $target): array => ['metric' => ['instance' => $target[0]], 'value' => [1, $target[1]]],
            $targets,
        )]]),
    ]);
}

/** @return array<string, string> The actual state of each exporter, by Node name. */
function metrics_status_actuals(): array
{
    return collect(app(MetricsStatusReader::class)->status()->toArray()['exporters'])->pluck('actual', 'name')->all();
}

it('reports an exporter active only when both of its targets are up', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_node('web', '10.44.0.4', RoleName::AppProd);
    metrics_status_node('db', '10.44.0.5', RoleName::AppProd);
    metrics_status_fake([
        ['10.44.0.3:9100', '1'], ['10.44.0.3:9102', '1'],
        ['10.44.0.4:9100', '1'], ['10.44.0.4:9102', '0'],
    ]);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['prometheus'])->toBe('healthy')
        ->and($status['grafana'])->toBe('healthy')
        ->and(metrics_status_actuals())->toBe(['db' => 'inactive', 'metrics' => 'active', 'web' => 'inactive'])
        ->and($status['reconcile_status'])->toBe('degraded');

    Http::assertSent(static fn (Request $request): bool => $request->method() === 'GET'
        && $request->url() === 'http://10.44.0.3:3000/api/health'
        && ! $request->hasHeader('Authorization'));
});

it('reports Grafana healthy when its health endpoint passes even if Prometheus fails', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_credentials();
    Http::fake([
        'http://10.44.0.3:3000/api/health' => Http::response(['database' => 'ok', 'version' => '12.1.1']),
        '*/api/datasources' => Http::response([['type' => 'prometheus', 'uid' => 'prom']]),
        '*/api/datasources/proxy/uid/prom/api/v1/query*' => Http::response('', 502),
    ]);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['grafana'])->toBe('healthy')
        ->and($status['prometheus'])->toBe('unhealthy')
        ->and(metrics_status_actuals())->toBe(['metrics' => 'unknown']);
});

it('reports Grafana healthy when its health endpoint passes even if stored credentials are missing', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    test()->mock(MetricsCredentialManager::class, fn ($mock) => $mock->shouldReceive('storedCredentials')
        ->andThrow(new ResourceOperationException('metrics.credentials_missing', 'Metrics credentials are missing.', 422)));
    Http::fake([
        'http://10.44.0.3:3000/api/health' => Http::response(['database' => 'ok', 'version' => '12.1.1']),
        '*' => Http::response('', 502),
    ]);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['grafana'])->toBe('healthy')
        ->and($status['prometheus'])->toBe('unhealthy')
        ->and(metrics_status_actuals())->toBe(['metrics' => 'unknown']);
});

it('reports Grafana unhealthy from its own health endpoint even when Prometheus answers', function (mixed $health): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_fake([['10.44.0.3:9100', '1'], ['10.44.0.3:9102', '1']], $health);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['prometheus'])->toBe('healthy')
        ->and($status['grafana'])->toBe('unhealthy')
        ->and(metrics_status_actuals())->toBe(['metrics' => 'active']);
})->with([
    '503 failing database' => [fn () => Http::response(['database' => 'failing'], 503)],
    '200 failing database' => [fn () => Http::response(['database' => 'failing'], 200)],
    '200 non-grafana body' => [fn () => Http::response('<html>error</html>', 200)],
    '302 redirect' => [fn () => Http::response('', 302, ['Location' => '/login'])],
]);

it('reports Grafana unknown when its health endpoint cannot be reached even if Prometheus answers', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_fake([['10.44.0.3:9100', '1'], ['10.44.0.3:9102', '1']], Http::failedConnection());

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['prometheus'])->toBe('healthy')
        ->and($status['grafana'])->toBe('unknown');
});

it('reports Grafana unknown and Prometheus unhealthy when Grafana is unreachable', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_credentials();
    Http::fake(['*' => Http::failedConnection()]);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['grafana'])->toBe('unknown')
        ->and($status['prometheus'])->toBe('unhealthy')
        ->and(metrics_status_actuals())->toBe(['metrics' => 'unknown']);
});

it('reports Grafana unknown without HTTP calls when the Metrics Node has no WireGuard address', function (): void {
    metrics_status_node('metrics', null, RoleName::Metrics);
    metrics_status_credentials();
    Http::fake();

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['grafana'])->toBe('unknown')
        ->and($status['prometheus'])->toBe('unhealthy')
        ->and($status['exporters'])->toBe([]);
    Http::assertNothingSent();
});

it('reports unhealthy services and unknown exporters when Prometheus does not answer', function (): void {
    metrics_status_node('metrics', '10.44.0.3', RoleName::Metrics);
    metrics_status_credentials();
    Http::fake(['*' => Http::response('', 502)]);

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['prometheus'])->toBe('unhealthy')
        ->and($status['grafana'])->toBe('unhealthy')
        ->and(metrics_status_actuals())->toBe(['metrics' => 'unknown']);
});

it('reports a disabled Metrics role without querying Prometheus', function (): void {
    Http::fake();

    $status = app(MetricsStatusReader::class)->status()->toArray();

    expect($status['enabled'])->toBeFalse()
        ->and($status['prometheus'])->toBe('disabled')
        ->and($status['grafana'])->toBe('disabled');
    Http::assertNothingSent();
});
