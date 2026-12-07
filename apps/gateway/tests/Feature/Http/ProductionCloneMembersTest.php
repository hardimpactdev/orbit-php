<?php

declare(strict_types=1);

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\InstanceCloneProjection;
use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Projects\ProjectType;
use App\Http\Mcp\ApiDispatcher;
use App\Http\Mcp\ApiOperationTool;
use App\Http\Mcp\ToolManifest;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Models\ProcessDefinition;
use App\Models\Route;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request as ClientRequest;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/../Domain/Instances/ContainerInstanceHelpers.php';

/** @return array{Instance,Node,array{node_id:int,name:string,preview_name:string},ArrayObject,ArrayObject} */
function productionCloneMembersFixture(int $planStatus = 200, string $runtime = 'systemd', bool $memberWorker = true, bool $managedEnv = false): array
{
    Queue::fake();
    $plan = new ArrayObject;
    $blobs = new ArrayObject;
    $plans = $memberWorker ? ['instance.clone.r1', 'instance.clone.r2'] : ['instance.clone.r1'];
    RustExecutorFixture::install($plans, [], [], test()->beforeApplicationDestroyed(...));
    config(['orbit.rust_families' => 'instance', 'orbit.rust_receipt_plans' => ['instance.clone'],
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    Http::fake(['*/engine/instance-clone-plan' => function (ClientRequest $request) use ($plan, $planStatus) {
        $plan->exchangeArray($request->data());

        return Http::response(['steps' => [['name' => 'member-ownership-check', 'node' => 0, 'target' => 'gateway', 'action' => 'clone.member.ownership',
            'after' => [], 'budget_ms' => 60_000, 'resend_ms' => 10_000, 'mode' => 'local']]], $planStatus);
    }]);
    Http::preventStrayRequests();
    test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(
        static fn (int $node, array $orders): array => array_map(static fn (SignedExecutorOrder $order): array => [
            'status' => 'output', 'action' => 'file.read', 'operation' => $order->operation, 'target' => (string) $node, 'stdout' => '{"state":"absent"}',
        ], $orders));
    $bus = test()->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->byDefault();
    $bus->shouldReceive('putContent')->andReturnUsing(function (int $node, string $content) use ($blobs): array {
        $digest = hash('sha256', $content);
        $blobs[$digest] = $content;

        return ['sha256' => $digest];
    });
    SwampNodeFixture::ensure();
    test()->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('root-certificate');
    $operator = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'clone-member-gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.1',
        'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $operator->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $source = containerDefaultNode(name: 'clone-member-source', listed: false);
    $production = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'clone-member-target', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.14',
        'public_ssh_host' => '10.44.0.14', 'user' => 'orbit', 'tld' => 'prod.test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $production->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
    $project = containerDefaultProject(ProjectType::LaravelApp);
    $candidate = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $source->id, 'name' => 'default', 'checkout_path' => '/home/orbit/apps/tool',
        'branch' => 'main', 'source_is_laravel' => false, 'status' => 'active', 'provisioning_step' => 'active', 'starting_commit' => str_repeat('a', 40),
    ]);
    test()->withServerVariables(['REMOTE_ADDR' => $operator->wireguard_ip]);
    test()->postJson("/api/v1/projects/{$project->id}/process-definitions", ['name' => 'worker', 'environments' => ['production'],
        'spec' => ['runtime' => $runtime, 'command' => $runtime === 'docker' ? ['sleep', '131'] : ['/bin/sleep', '131'],
            ...($runtime === 'docker' ? ['image' => 'busybox:1.36'] : [])]])->assertCreated();
    // Synthetic input for the binding test. The public API forbids environment on this definition shape.
    if ($managedEnv) {
        $definition = ProcessDefinition::query()->where('project_id', $project->id)->sole();
        $definition->update(['spec' => [...$definition->spec, 'environment' => ['PROOF_FIXTURE' => 'clone-value']]]);
    }
    test()->postJson("/api/v1/projects/{$project->id}/schedule-definitions", ['name' => 'timer', 'environments' => ['production'],
        'spec' => ['command' => '/bin/true', 'calendar' => '*-*-* 03:00:00', 'timeout_seconds' => 30]])->assertCreated();

    return [$candidate, $operator, ['node_id' => $production->id, 'name' => 'primary', 'preview_name' => 'preview'], $plan, $blobs];
}

it('binds covered members and refreshes the failed Process render on retry', function (): void {
    [$candidate, , $body, $plan, $blobs] = productionCloneMembersFixture();
    $url = "/api/v1/instances/{$candidate->id}/clone";
    $id = $this->postJson($url, $body, ['Idempotency-Key' => 'member-first'])->assertAccepted()
        ->assertJsonMissingPath('data.input.rust_clone.members')->json('data.id');
    $this->postJson($url, $body, ['Idempotency-Key' => 'member-first'])->assertAccepted()->assertJsonPath('data.id', $id);
    $this->postJson($url, [...$body, 'name' => 'other'], ['Idempotency-Key' => 'member-first'])->assertConflict()
        ->assertJsonPath('error.code', 'operation.idempotency_conflict');
    $operation = Operation::query()->findOrFail($id);
    $process = Process::query()->sole();
    $schedule = Schedule::query()->sole();
    $memberKey = 'process-'.$process->id;
    $intent = $operation->input['rust_clone']['members'];
    $unit = $intent[$memberKey]['units']['service'];
    expect($operation->state['engine']['owner'])->toBe('rust')
        ->and($plan['rust_clone']['members'][$memberKey]['units']['service'])->toBe(['name' => $unit['name']])
        ->and($blobs[$unit['sha256']])->toContain("X-Orbit-Process-ID={$process->id}", 'User=orbit-app-'.$candidate->project_id, '131')
        ->and($process->desired_state->value)->toBe('stopped')
        ->and($schedule->desired_timer_state->value)->toBe('disabled');
    foreach ($intent['schedule-'.$schedule->id]['units'] as $scheduleUnit) {
        expect($blobs[$scheduleUnit['sha256']])->toContain("X-Orbit-Schedule-ID={$schedule->id}");
    }

    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => 'running', 'state' => [...$operation->state, 'engine' => [...$operation->state['engine'],
        'started_ms' => $now, 'finished_ms' => $now, 'receipt_outcome' => ['status' => 'failed', 'failed_step' => 'member-ownership-check']]]])->save();
    OperationEngineStep::query()->where('operation_id', $id)->update(['status' => 'failed', 'error_code' => 'instance.clone_member_conflict']);
    app(InstanceCloneProjection::class)->applyReceipt($operation);
    expect($operation->refresh()->failed_step)->toBe('Install the Processes and Schedules')
        ->and($process->refresh()->error_code)->toBe('instance.clone_member_conflict')
        ->and($schedule->refresh()->error_code)->toBe('instance.clone_member_conflict');

    $this->putJson("/api/v1/projects/{$candidate->project_id}/process-definitions/worker", ['name' => 'worker', 'environments' => ['production'],
        'spec' => ['command' => ['/bin/sleep', '132']]])->assertOk();
    $retry = $this->postJson($url, $body, ['Idempotency-Key' => 'member-retry'])->assertAccepted()->json('data.id');
    $retryPlan = Operation::query()->findOrFail($retry)->input['rust_clone']['members'];
    expect($retryPlan[$memberKey]['units']['service']['name'])->toBe($unit['name'])
        ->and($blobs[$retryPlan[$memberKey]['units']['service']['sha256']])->toContain('132')
        ->and(Process::query()->sole()->id)->toBe($process->id)
        ->and(Schedule::query()->sole()->id)->toBe($schedule->id);
});

it('binds stored managed Process environment bytes through the keyed path and private content store', function (): void {
    [$candidate, , $body, , $blobs] = productionCloneMembersFixture(managedEnv: true);
    $reply = $this->postJson("/api/v1/instances/{$candidate->id}/clone", $body)->assertAccepted()
        ->assertJsonMissingPath('data.input.rust_clone.members');
    $process = Process::query()->sole();
    $member = Operation::query()->findOrFail($reply->json('data.id'))->input['rust_clone']['members']['process-'.$process->id];
    $content = "# Orbit Process {$process->id}\nPROOF_FIXTURE=\"clone-value\"\n";
    expect($member['environment']['path'])->toBe(ProcessRuntimeDigest::environmentPath($process->id, $content))
        ->and($member['environment']['path'])->not->toContain(hash('sha256', $content))
        ->and($blobs[$member['environment']['sha256']])->toBe($content)
        ->and($blobs[$member['units']['service']['sha256']])->toContain('EnvironmentFile='.$member['environment']['path'])
        ->and($reply->getContent())->not->toContain('clone-value', hash('sha256', $content));
});

it('rolls back member records when the executor cannot run the plan', function (bool $mcp, bool $memberWorker): void {
    [$candidate, $operator, $body] = productionCloneMembersFixture(412, memberWorker: $memberWorker);
    $initialActivityCount = Activity::query()->count();
    if ($mcp) {
        $manifest = collect(ToolManifest::default()->definitions())->firstWhere('name', 'instance-clone');
        $caller = Request::create('/mcp', 'POST', server: ['REMOTE_ADDR' => $operator->wireguard_ip]);
        $reply = (new ApiOperationTool($manifest, app(ApiDispatcher::class)))->handle(new Laravel\Mcp\Request([
            'candidate' => $candidate->id, ...$body,
        ]), $caller);
        $document = json_decode((string) $reply->content(), true, flags: JSON_THROW_ON_ERROR);
        expect($document['status'])->toBe(409)->and($document['error']['code'])->toBe('instance.executor_unavailable');
    } else {
        $this->postJson("/api/v1/instances/{$candidate->id}/clone", $body)->assertConflict()->assertHeader('X-Orbit-Request-Id')
            ->assertJsonPath('error.code', 'instance.executor_unavailable');
    }
    expect(Instance::query()->count())->toBe(1)
        ->and(Route::query()->exists())->toBeFalse()
        ->and(Process::query()->exists())->toBeFalse()
        ->and(Schedule::query()->exists())->toBeFalse()
        ->and(Operation::query()->where('kind', 'instance.clone')->exists())->toBeFalse()
        ->and(Activity::query()->count())->toBe($initialActivityCount);
})->with(['HTTP destination feature' => [false, true], 'MCP destination feature' => [true, true], 'old Rust worker' => [false, false]]);

it('uses Swamp for member clones when Rust admission is switched off', function (string $setting, string|array $value): void {
    [$candidate, , $body, $plan] = productionCloneMembersFixture();
    config([$setting => $value]);

    $id = $this->postJson("/api/v1/instances/{$candidate->id}/clone", $body)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect($plan->count())->toBe(0)
        ->and($operation->input)->not->toHaveKey('rust_clone')
        ->and($operation->state)->toHaveKey('swamp_start')
        ->and($operation->input['members'])->toHaveCount(1)
        ->and($operation->input['schedule_members'])->toHaveCount(1);
})->with([
    'Instance family disabled' => ['orbit.rust_families', ''],
    'clone receipt plan disabled' => ['orbit.rust_receipt_plans', []],
    'operator exclusion rollback' => ['orbit.rust_excluded_operations', 'instance.clone'],
]);

it('keeps the existing Swamp plan when the clone contains a Docker Process', function (): void {
    [$candidate, , $body, $plan] = productionCloneMembersFixture(runtime: 'docker');
    $id = $this->postJson("/api/v1/instances/{$candidate->id}/clone", $body)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect($plan->count())->toBe(0)->and($operation->input)->not->toHaveKey('rust_clone')
        ->and($operation->state)->toHaveKey('swamp_start');
});
