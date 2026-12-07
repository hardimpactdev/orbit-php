<?php

declare(strict_types=1);

use App\Domain\Agents\AgentStateView;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentCommands\AgentCommandRunner;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\UnitStability;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Sleep;
use Orbit\Extensions\AiRouter\Domain\AiRouterProcess;
use Orbit\Extensions\AiRouter\Infrastructure\NativeAiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Models\AiRouterProcessSource;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    Bus::fake([StartAdmittedSwampRun::class]);
    // The collector's create runs on the executor; its environment file is sealed to the Node's recipient key.
    $this->executor = RustExecutorFixture::install(['process.create.r1'], [...RustProcessLifecycle::CreateActions, RustProcessLifecycle::EnvironmentAction],
        [...RustProcessLifecycle::CreateFeatures, UnitStability::Feature], $this->beforeApplicationDestroyed(...));
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->node->forceFill(['executor_database_recipient' => base64_encode(sodium_crypto_box_publickey(sodium_crypto_box_keypair()))])->saveQuietly();
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    // The legacy source removal is a frozen agent call outside what this test proves; no other agent command may run.
    $this->mock(AgentCommandRunner::class, fn ($mock) => $mock->shouldReceive('run')
        ->withArgs(static fn ($node, string $command): bool => $command === 'ai-router.remove-source')->andReturn(['removed' => false]));
    $this->environment = ['AI_ROUTER_CLIPROXY_URL' => 'http://127.0.0.1:8317', 'AI_ROUTER_MANAGEMENT_KEY' => 'management-secret',
        'AI_ROUTER_READ_TOKEN' => 'read', 'AI_ROUTER_CONTROL_TOKEN' => 'control', 'AI_ROUTER_CACHE_HOST' => '10.44.0.9',
        'AI_ROUTER_CACHE_PORT' => '6379', 'AI_ROUTER_CACHE_USERNAME' => '', 'AI_ROUTER_CACHE_PASSWORD' => 'cache-secret'];
    // The collector Process Operation ends, as its run's projection records it, the first time the converge's wait sleeps; with no
    // end it keeps running.
    $this->ends = function (?OperationStatus $end, ?string $code = null): void {
        Sleep::fake(syncWithCarbon: true);
        Sleep::whenFakingSleep(static function () use ($end, $code): void {
            $operation = Operation::query()->where('target_type', 'process')->latest('id')->first();
            if ($end !== null && $operation instanceof Operation && ! $operation->status->terminal()) {
                $operation->update(['status' => $end, 'error_code' => $code, 'finished_at' => now()]);
            }
        });
    };
});

it('creates the collector through the normal Process create, whose operation secret carries its environment, and waits for it', function (): void {
    ($this->ends)(OperationStatus::Succeeded);

    app(NativeAiRouterRuntimeLifecycle::class)->converge($this->node, $this->environment);

    $process = Process::query()->where('name', AiRouterProcess::NAME)->sole();
    $operation = Operation::query()->where('target_type', 'process')->sole();
    expect($operation->kind)->toBe('process.create')
        ->and($operation->target_id)->toBe($process->id)
        ->and($process->runtime_config['environment'])->toMatchArray(['AI_ROUTER_MANAGEMENT_KEY' => 'management-secret', 'AI_ROUTER_PORT' => '8787'])
        ->and(AiRouterProcessSource::query()->findOrFail($process->id)->activation_pending)->toBeFalse()
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and(json_encode([$operation->state, $operation->input]))->not->toContain('management-secret');
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    // The unit names the environment file and holds no secret.
    $unit = app(SystemdProcessRenderer::class)->render($process, app(ProcessTargetResolver::class)->forInstallation($process));
    expect($unit)->toContain('EnvironmentFile=/etc/orbit/processes/'.$process->id.'/')
        ->and($unit)->not->toContain('management-secret')->and($unit)->not->toContain('cache-secret');
});

it('updates an existing collector through the normal Process update', function (): void {
    $this->executor->plans = ['process.update.r1'];
    $this->executor->actions = ['account.read', 'file.read', 'file.sealed.digest.ensure', 'process.environment.prune',
        'systemd.unit.file.converge', 'systemd.unit.read'];
    $this->executor->features = ['systemd.unit.read_effective'];
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    $this->mock(NodeReadBus::class)->shouldReceive('readAll')->once()->andReturnUsing(static function (int $node, array $orders): array {
        return array_map(static fn (SignedExecutorOrder $order): array => [
            'status' => 'output', 'action' => 'account.read', 'target' => (string) $node, 'operation' => $order->operation,
            'stdout' => '{"state":"present","user":"orbit","uid":1000,"home":"/home/orbit"}',
        ], $orders);
    });

    $collector = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => AiRouterProcess::NAME,
        'runtime' => 'systemd', 'runtime_config' => ['command' => [AiRouterProcess::EXECUTABLE, 'service', 'ai-router-collector']],
        'working_directory' => '/', 'restart_policy' => 'unless-stopped', 'desired_state' => 'running', 'status' => 'active']);
    ($this->ends)(OperationStatus::Succeeded);

    app(NativeAiRouterRuntimeLifecycle::class)->converge($this->node, $this->environment);

    $operation = Operation::query()->where('target_type', 'process')->sole();
    expect($operation->kind)->toBe('process.update')
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and(Process::query()->where('name', AiRouterProcess::NAME)->sole()->id)->toBe($collector->id)
        ->and($collector->refresh()->runtime_config['environment']['AI_ROUTER_CACHE_PASSWORD'])->toBe('cache-secret');
});

it('fails setup with ai_router.collector_failed when the collector Process Operation failed', function (): void {
    ($this->ends)(OperationStatus::Failed, 'process.start_failed');

    $failure = null;
    try {
        app(NativeAiRouterRuntimeLifecycle::class)->converge($this->node, $this->environment);
    } catch (ResourceOperationException $exception) {
        $failure = $exception;
    }

    $operation = Operation::query()->where('target_type', 'process')->sole();
    expect($failure?->errorCode)->toBe('ai_router.collector_failed')
        ->and($failure?->details)->toBe(['operation_id' => $operation->id, 'error_code' => 'process.start_failed']);
});

it('answers 409 ai_router.collector_pending with the Operation while the collector Process Operation still runs', function (): void {
    ($this->ends)(null);

    $pending = null;
    try {
        app(NativeAiRouterRuntimeLifecycle::class)->converge($this->node, $this->environment);
    } catch (ResourceOperationException $exception) {
        $pending = $exception;
    }

    $operation = Operation::query()->where('target_type', 'process')->sole();
    expect($pending?->errorCode)->toBe('ai_router.collector_pending')
        ->and($pending?->status)->toBe(409)
        ->and($pending?->details)->toBe(['operation_id' => $operation->id])
        ->and($operation->status->terminal())->toBeFalse();
});
