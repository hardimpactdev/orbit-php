<?php

declare(strict_types=1);

use App\Actions\Schedules\RunScheduleAction;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;

uses(LazilyRefreshDatabase::class);

function scheduleRunPeer(string $name, string $address): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'user' => 'orbit',
        'wireguard_ip' => $address, 'public_ssh_host' => $address,
    ]));
}

function scheduleRunCheckout(Node $node): Instance
{
    $project = Project::query()->create([
        'name' => 'Callback checkout', 'slug' => 'callback-checkout',
        'repository_url' => 'https://github.com/example/callback-checkout.git',
    ]);

    return Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/srv/workspace', 'status' => 'active', 'provisioning_step' => 'active',
    ]));
}

beforeEach(function (): void {
    Queue::fake();
    $this->host = scheduleRunPeer('timer-host', '10.44.0.8');
    $this->schedule = Schedule::query()->create([
        'target_type' => Node::class, 'target_id' => $this->host->id, 'host_node_id' => $this->host->id,
        'name' => 'cleanup', 'calendar' => '*-*-* *:*:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'node',
    ]);
    $this->path = '/api/v1/schedules/'.$this->schedule->id;
    $this->withServerVariables(['REMOTE_ADDR' => $this->host->wireguard_ip]);
});

it('admits a retained timer host without an edge and permits only one open scoped run', function (): void {
    $first = $this->post($this->path.'/run', headers: ['Idempotency-Key' => 'first-invocation'])
        ->assertAccepted()->assertJsonPath('data.kind', 'schedule.run')->json('data.id');

    $this->post($this->path.'/run', headers: ['Idempotency-Key' => 'first-invocation'])
        ->assertAccepted()->assertJsonPath('data.id', $first);
    $this->post($this->path.'/run', headers: ['Idempotency-Key' => 'second-invocation'])
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    $this->getJson($this->path)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    $this->deleteJson($this->path)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');

    $this->assertDatabaseCount(Operation::class, 1);
    expect(Operation::query()->findOrFail($first)->callerNodeId())->toBe($this->host->id)
        ->and($this->host->accessibleNodes()->exists())->toBeFalse();
});

it('refuses the scoped Run for the wrong caller or a noneligible Schedule', function (array $changes, string $caller, string $error): void {
    $other = scheduleRunPeer('other-peer', '10.44.0.9');
    if ($caller === 'moved') {
        $changes['target_id'] = $other->id;
    }
    $this->schedule->update($changes);
    $address = match ($caller) {
        'other' => $other->wireguard_ip,
        'unknown' => '10.44.0.99',
        default => $this->host->wireguard_ip,
    };

    $this->withServerVariables(['REMOTE_ADDR' => $address])
        ->post($this->path.'/run')->assertForbidden()->assertJsonPath('error.code', $error);

    $this->assertDatabaseCount(Operation::class, 0);
})->with([
    'another peer' => [[], 'other', 'node_access.required'],
    'unknown peer' => [[], 'unknown', 'peer.identity_unknown'],
    'disabled' => [['desired_timer_state' => 'disabled'], 'host', 'node_access.required'],
    'removing' => [['status' => 'removing'], 'host', 'node_access.required'],
    'moved with stale host' => [[], 'moved', 'node_access.required'],
    'native cron' => [['trigger' => 'swamp'], 'host', 'node_access.required'],
]);

it('checks current placement again before recording a run for a previously authorized host', function (): void {
    $destination = scheduleRunPeer('destination', '10.44.0.9');
    Schedule::query()->whereKey($this->schedule->id)->update(['target_id' => $destination->id, 'host_node_id' => $destination->id]);

    expect(fn () => app(RunScheduleAction::class)->admit($this->schedule, $this->host, scopedHostRun: true))
        ->toThrow(ResourceOperationException::class, 'Node access is required.');

    $this->assertDatabaseCount(Operation::class, 0);
});

it('admits a scoped Run from the host through MCP', function (): void {
    config(['app.url' => 'https://gateway.orbit']);
    $this->postJson('https://gateway.orbit/mcp', [
        'jsonrpc' => '2.0',
        'id' => 1,
        'method' => 'tools/call',
        'params' => ['name' => 'schedule-run', 'arguments' => ['schedule' => $this->schedule->id]],
    ])->assertOk()->assertJsonMissingPath('error')->assertJsonPath('result.isError', false);

    $operation = Operation::query()->sole();
    expect($operation->kind)->toBe('schedule.run')
        ->and($operation->callerNodeId())->toBe($this->host->id)
        ->and($this->host->accessibleNodes()->exists())->toBeFalse();
});

it('keeps owner authority for a disabled Schedule', function (): void {
    $this->schedule->update(['desired_timer_state' => 'disabled']);
    $this->host->accessibleNodes()->attach($this->host->id);

    $this->post($this->path.'/run')->assertAccepted();
    $this->assertDatabaseCount(Operation::class, 1);
});

it('admits an Instance checkout Schedule from its current timer host', function (): void {
    $this->host->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $instance = scheduleRunCheckout($this->host);
    $this->schedule->update(['target_type' => Instance::MorphAlias, 'target_id' => $instance->id]);

    $this->post($this->path.'/run')->assertAccepted()->assertJsonPath('data.kind', 'schedule.run');
    expect(Operation::query()->sole()->callerNodeId())->toBe($this->host->id);
});

it('refuses the recorded timer host after the Instance checkout moves', function (): void {
    $instance = scheduleRunCheckout($this->host);
    $this->schedule->update(['target_type' => Instance::MorphAlias, 'target_id' => $instance->id]);
    $destination = scheduleRunPeer('new-checkout-host', '10.44.0.9');
    $instance->forceFill(['node_id' => $destination->id])->saveQuietly();

    $this->post($this->path.'/run')->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    $this->assertDatabaseCount(Operation::class, 0);
});

it('denies scoped Run for a container placement with a retained Node trigger', function (string $placement): void {
    $instance = scheduleRunCheckout($this->host);
    if ($placement === 'release') {
        $instance->forceFill(['production_release_started_at' => now(), 'production_release' => ['live' => str_repeat('a', 40)]])->saveQuietly();
    } else {
        $this->host->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
        $instance->runtime()->create([
            'node_id' => $this->host->id, 'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id,
            'bridge_address' => '10.253.0.2', 'power_state' => 'running', 'runtime_version' => 'test', 'agent_version' => 'test',
        ]);
    }
    $this->schedule->update(['target_type' => Instance::MorphAlias, 'target_id' => $instance->id]);

    $this->post($this->path.'/run')->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    $this->assertDatabaseCount(Operation::class, 0);
})->with(['development', 'release']);
