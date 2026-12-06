<?php

declare(strict_types=1);

use App\Domain\AppDev\ClusterRouterDnsSelectionReconciler;
use App\Domain\AppDev\PrivateDnsAnswerExpiry;
use App\Domain\Clusters\ClusterState;
use App\Domain\Firewall\RouterLanIngressReconciler;
use App\Domain\Routes\BoundedRouteDnsGrace;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Activity;
use App\Models\Cluster;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Carbon;
use Illuminate\Support\Sleep;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->clock = (object) ['now' => 1000.0];
    $clock = $this->clock;
    $this->deadline = new CommandDeadline(static fn (): float => $clock->now);
    app()->instance(CommandDeadline::class, $this->deadline);
    $this->cluster = Cluster::query()->create(['name' => 'activation-fixture', 'state' => ClusterState::Inactive]);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'activation-member', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'cluster_id' => $this->cluster->id, 'wireguard_ip' => '10.44.0.17', 'public_ssh_host' => '192.0.2.17', 'user' => 'orbit',
    ]));
    $caller = SwampNodeFixture::ensure();
    $caller->accessibleNodes()->attach($node);
    $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip]);
    $this->endpoint = "/api/v1/clusters/{$this->cluster->id}/activate";
    $this->dns = $this->mock(ClusterRouterDnsSelectionReconciler::class);
    $this->firewall = $this->mock(RouterLanIngressReconciler::class);
});

it('finalizes the failed Activity after forward work and cleanup exhaust their budgets', function (): void {
    $this->firewall->shouldReceive('expand')->once()->andReturnUsing(function (): void {
        expect($this->deadline->cap(55))->toBe(45.0);
        $this->clock->now += 45.0;

        try {
            $this->deadline->cap(1.0);
        } catch (ResourceOperationException $exception) {
            throw new RuntimeException('Firewall convergence timed out.', previous: $exception);
        }
    });
    $this->firewall->shouldReceive('prune')->once()->andReturnUsing(function (): void {
        expect($this->deadline->cap(55))->toBe(8.0);
        $this->clock->now += 8.0;
        $this->deadline->cap(1.0);
    });
    $this->dns->shouldNotReceive('expand', 'prune');

    $this->postJson($this->endpoint)
        ->assertStatus(504)
        ->assertHeader('X-Orbit-Request-Id')
        ->assertJsonPath('error.code', 'cluster.activation_timeout');

    $activity = Activity::query()->where('command', 'cluster:activate')->sole();
    expect($activity->status)->toBe('failed')
        ->and($activity->error_code)->toBe('cluster.activation_timeout')
        ->and($this->cluster->refresh()->state)->toBe(ClusterState::Inactive)
        ->and($this->deadline->isBounded())->toBeFalse()
        ->and(Operation::query()->count())->toBe(0);
});

it('reconciles an active Cluster after a timeout during prune', function (): void {
    $this->firewall->shouldReceive('expand')->twice();
    $this->firewall->shouldReceive('prune')->once();
    $this->dns->shouldReceive('expand')->twice();
    $attempt = 0;
    $this->dns->shouldReceive('prune')->twice()->andReturnUsing(function () use (&$attempt): void {
        if (++$attempt === 1) {
            expect($this->cluster->refresh()->state)->toBe(ClusterState::Active)
                ->and($this->deadline->cap(55))->toBe(8.0);
            $this->clock->now += 8.0;
            $this->deadline->cap(1.0);
        }
    });

    $this->postJson($this->endpoint)->assertStatus(504)->assertJsonPath('error.code', 'cluster.activation_timeout');
    $this->postJson($this->endpoint)->assertOk()->assertJsonPath('data.state', 'active');

    expect(Operation::query()->count())->toBe(0);
});

it('keeps the existing Router requirement and refuses before publication', function (): void {
    $this->cluster->update(['tld' => 'activation']);
    $this->dns->shouldNotReceive('expand', 'prune');
    $this->firewall->shouldNotReceive('expand', 'prune');

    $this->postJson($this->endpoint)->assertConflict()->assertJsonPath('error.code', 'cluster.router_required');
    expect($this->cluster->refresh()->state)->toBe(ClusterState::Inactive);
});

it('preserves the full grace when it exceeds this attempt and uses the saved move on retry', function (): void {
    Sleep::fake();
    $grace = new BoundedRouteDnsGrace(new PrivateDnsAnswerExpiry, $this->deadline);
    $movedAt = Carbon::now()->subSeconds(5);
    $end = $this->deadline->startBoundedRequest(45, 8);
    $this->clock->now += 30.0;

    try {
        expect(fn () => $grace->waitAfter($movedAt))
            ->toThrow(ResourceOperationException::class, 'command deadline was exceeded');
        Sleep::assertNeverSlept();
    } finally {
        $end();
    }

    $end = $this->deadline->startBoundedRequest(45, 8);
    try {
        $grace->waitAfter($movedAt);
        Sleep::assertSlept(fn ($duration): bool => $duration->totalSeconds >= 25 && $duration->totalSeconds <= 26);
    } finally {
        $end();
    }
});
