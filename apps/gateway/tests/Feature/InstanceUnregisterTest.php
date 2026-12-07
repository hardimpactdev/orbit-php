<?php

declare(strict_types=1);

use App\Actions\Instances\StartInstanceDestroyAction;
use App\Actions\Instances\StartInstanceRestoreAction;
use App\Actions\Instances\StartInstanceUnregisterAction;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\DirectInstanceDestroyIntent;
use App\Domain\Instances\InstanceRemovalKind;
use App\Domain\Instances\InstanceRemovalStatus;
use App\Domain\Instances\InstanceRemovalStep;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\InstanceUnregisterFirewall;
use App\Domain\Instances\InstanceUnregisterProjection;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Processes\ProcessLifecycleInput;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\RemotePrograms\ProgramResult;
use App\Domain\RemotePrograms\RemoteProgramRunner;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RouteStatus;
use App\Domain\Schedules\NativeSchedules;
use App\Domain\Schedules\ScheduleRuntimeAccount;
use App\Domain\Schedules\ScheduleRuntimeAccountResolver;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Mcp\ApiDispatcher;
use App\Http\Mcp\ApiOperationTool;
use App\Http\Mcp\ToolManifest;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Activity;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
use App\Models\Schedule;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Filesystem\Filesystem;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Request as HttpRequest;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Laravel\Mcp\Request as McpRequest;

uses(LazilyRefreshDatabase::class);

/**
 * A host checkout Instance with a published Route, a Process, a Schedule, auto-deploy, an environment value and a SQLite record.
 * Its checkout is a real folder, so a test can prove that it survives.
 */
beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-root-certificate');
    $this->mock(RemoteProgramRunner::class)->shouldReceive('run')->never();
    // Schedule trigger removal is Swamp's; the test records which Instances admission asked it for.
    $this->scheduleCalls = new ArrayObject;
    app()->instance(NativeSchedules::class, new class($this->scheduleCalls)
    {
        public function __construct(private ArrayObject $calls) {}

        public function remove(Schedule $schedule): void
        {
            $this->calls->append($schedule->id);
        }

        /** @param list<int> $instances */
        public function removeForInstances(array $instances): void
        {
            $this->calls->append($instances);
        }
    });
    // The Schedule's runtime account, as the Node agent reports it.
    $this->mock(ScheduleRuntimeAccountResolver::class)->shouldReceive('resolve')->andReturn(new ScheduleRuntimeAccount('orbit', 'orbit', '/home/orbit', '/bin/bash'));
    $this->root = sys_get_temp_dir().'/orbit-unregister-'.bin2hex(random_bytes(6));
    $this->checkout = $this->root.'/apps/fixture/default';
    mkdir($this->checkout.'/.git', 0o755, true);
    file_put_contents($this->checkout.'/.git/HEAD', "ref: refs/heads/main\n");
    file_put_contents($this->checkout.'/.env', "APP_NAME=fixture\n");
    file_put_contents($this->checkout.'/README.md', "kept\n");
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'unregister-node', 'status' => 'active', 'platform' => 'linux',
        'architecture' => 'x86_64', 'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key', 'ssh_host_fingerprint' => 'fixture']));
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $this->swamp = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'control', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-control-key']));
    $this->swamp->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    $this->project = Project::query()->create(['name' => 'Unregister fixture', 'slug' => 'unregister-fixture', 'type' => 'node-package',
        'repository_url' => 'https://github.com/example/unregister-fixture.git', 'default_branch' => 'main', 'root' => 'public']);
    $this->instance = Instance::query()->create(['project_id' => $this->project->id, 'node_id' => $this->node->id, 'name' => 'default',
        'checkout_path' => $this->checkout, 'status' => 'active', 'source_layout' => 'checkout', 'root' => 'public',
        'branch' => 'main', 'starting_commit' => str_repeat('a', 40), 'auto_deploy' => true]);
    $this->route = Route::query()->create(['kind' => 'app', 'project_id' => $this->project->id, 'node_id' => $this->node->id,
        'provenance' => 'explicit', 'publication' => 'private', 'domain' => 'default.unregister.test', 'status' => 'pending']);
    $this->route->targets()->create(['instance_id' => $this->instance->id, 'position' => 0]);
    $this->route->update(['status' => 'active', 'sites_published' => true]);
    $this->process = Process::query()->create(['owner_type' => 'instance', 'owner_id' => $this->instance->id, 'name' => 'worker',
        'runtime' => 'systemd', 'runtime_config' => ['command' => ['/usr/bin/true']], 'desired_state' => 'running', 'status' => 'active']);
    $this->schedule = Schedule::query()->create(['target_type' => 'instance', 'target_id' => $this->instance->id, 'host_node_id' => $this->node->id,
        'name' => 'nightly', 'calendar' => '*-*-* 03:00:00', 'command' => 'true', 'timeout_seconds' => 60,
        'desired_timer_state' => 'enabled', 'status' => 'active', 'trigger' => 'swamp', 'swamp_workflow_id' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844']);
    DB::table('instance_environment_values')->insert(['instance_id' => $this->instance->id, 'env_key' => 'APP_KEY', 'env_value' => 'fixture']);
    DB::table('instance_deployments')->insert(['instance_id' => $this->instance->id, 'status' => 'succeeded', 'kind' => 'deploy', 'started_at' => now()]);
    $this->sqlite = DatabaseConnection::query()->create(['slug' => 'fixture-sqlite', 'driver' => 'sqlite', 'node_id' => $this->node->id,
        'path' => $this->checkout.'/database/database.sqlite', 'owner_instance_id' => $this->instance->id]);
    $this->unregister = fn (?Instance $instance = null): Operation => ($this->executor)(
        fn () => app(StartInstanceUnregisterAction::class)->execute(($instance ?? $this->instance)->fresh()));
    $this->terminal = static function (Operation $operation, string $status): void {
        $state = $operation->state;
        $now = now()->getTimestampMs();
        $state['engine'] = [...$state['engine'], 'started_ms' => $now, 'finished_ms' => $now,
            'receipt_outcome' => ['status' => $status]];
        $operation->update(['status' => OperationStatus::Running, 'started_at' => now(), 'state' => $state]);
        if ($status === 'succeeded') {
            DB::table('operation_engine_steps')->where('operation_id', $operation->id)->update(['status' => 'done']);
        }
        app(InstanceUnregisterProjection::class)->applyReceipt($operation);
    };
    $this->executor = function (Closure $call): mixed {
        $sites = app(DevelopmentSiteRepository::class)->renderAll();
        $node = $this->node;
        $render = app(NativeRoutePublicationInput::class)->snapshot($node, $sites, true);
        $caddy = $render['caddy']['content'];
        $this->app->forgetInstance(NodeReadBus::class);
        $reads = $this->mock(NodeReadBus::class);
        $reply = static function (int $id, SignedExecutorOrder $order) use ($caddy): array {
            $body = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
            $facts = match (true) {
                $body['action'] === 'systemd.unit.read' => ['load_state' => 'not-found', 'fragment_path' => '', 'unit_file_state' => '',
                    'job' => '', 'unit_drop_in_paths' => ''],
                $body['action'] === 'account.read' => ['home' => '/home/orbit', 'group' => 'orbit', 'gid' => 1000],
                ($body['input']['path'] ?? null) === '/' => ['state' => 'present', 'type' => 'directory', 'uid' => 0],
                ($body['input']['path'] ?? null) === '/etc/caddy/Caddyfile' => ['state' => 'present', 'type' => 'file',
                    'sha256' => hash('sha256', $caddy), 'size' => strlen($caddy),
                    'content' => ['base64' => base64_encode($caddy), 'offset' => 0, 'length' => strlen($caddy)]],
                default => ['state' => 'absent'],
            };

            return ['status' => 'output', 'action' => $body['action'], 'operation' => $order->operation,
                'target' => (string) $id, 'stdout' => json_encode($facts, JSON_THROW_ON_ERROR)];
        };
        $reads->shouldReceive('read')->andReturnUsing($reply);
        $reads->shouldReceive('readAll')->andReturnUsing(static fn (int $id, array $orders): array => array_map(
            static fn (SignedExecutorOrder $order): array => $reply($id, $order), $orders));

        return withUnregisterExecutor($this->root.'/worker.sqlite',
            ['file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'systemd.manager.ensure', 'config.apply',
                'executor.journal.read', 'account.read', 'directory.read', 'directory.discard', 'http.probe', 'tls.ensure_csr'],
            ['file.read_root', 'file.read_entries', 'file.ensure.path_guard', 'file.read.owner_line', 'file.read_content',
                'config.apply_native_reload', 'systemd.unit.ensure_reset_failed', 'file.ensure.absent_link_revision',
                'systemd.unit.read_effective', 'systemd.unit.read_unit_drop_ins', 'systemd.unit.strict_parity',
                'systemd.unit.ensure_preserve_enabled', 'systemd.manager.ensure_force'], $call);
    };
});

afterEach(function (): void {
    new Filesystem()->deleteDirectory($this->root);
});

function expectUnregisterRefusal(Closure $call, string $code): void
{
    try {
        $call();
        test()->fail("Expected {$code}.");
    } catch (ResourceOperationException $exception) {
        expect($exception->errorCode)->toBe($code);
    }
}

it('refuses HTTP and MCP when the Rust worker cannot bind cleanup', function (bool $routed): void {
    config()->set('orbit.rust_families', 'instance');
    config()->set('orbit.rust_socket', '/run/orbit-unregister-test.sock');
    if (! $routed) {
        $this->route->targets()->delete();
        $this->route->delete();
    }
    $this->node->accessibleNodes()->attach($this->node);

    $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
        ->postJson("/api/v1/instances/{$this->instance->id}/unregister")
        ->assertConflict()->assertHeader('X-Orbit-Request-Id')
        ->assertJsonPath('error.code', 'instance.executor_unavailable');

    $definition = collect(ToolManifest::default()->definitions())->firstWhere('name', 'instance-unregister');
    $tool = new ApiOperationTool($definition, app(ApiDispatcher::class));
    $reply = $tool->handle(new McpRequest(['instance' => $this->instance->id]),
        HttpRequest::create('/mcp', 'POST', server: ['REMOTE_ADDR' => $this->node->wireguard_ip]));
    $body = json_decode((string) $reply->content(), true, flags: JSON_THROW_ON_ERROR);
    expect(data_get($body, 'error.code'))->toBe('instance.executor_unavailable')
        ->and(InstanceRemoval::query()->count())->toBe(0)
        ->and(Operation::query()->count())->toBe(0)
        ->and(Activity::query()->where('command', 'instance:unregister')->count())->toBe(0)
        ->and($this->scheduleCalls->count())->toBe(0);
})->with(['routed' => [true], 'route-free' => [false]]);

/**
 * @param  list<string>  $actions
 * @param  list<string>  $features
 *
 * @template T
 *
 * @param  Closure(): T  $request
 * @return T
 */
function withUnregisterExecutor(string $storePath, array $actions, array $features, Closure $request): mixed
{
    // A private worker reports the identity of the same store. Keep the fixture PDO and its test transaction.
    $db = DB::connection();
    $original = $db->getDatabaseName();
    touch($storePath);
    $store = stat($storePath);
    config()->set([
        'orbit.rust_families' => 'instance',
        'orbit.rust_socket' => '/test/instance.sock',
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())),
    ]);
    Http::fake(['*/engine/local-plans' => Http::response([
        'plans' => ['instance.unregister.r1', 'instance.unregister.r2'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
    ])]);
    $client = new class($actions, $features) extends Client
    {
        public function __construct(private array $actions, private array $features) {}

        public function ping(): bool
        {
            return true;
        }

        public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
        {
            return new Payload(json_encode(['actions' => $this->actions, 'node_targets' => $this->actions,
                'features' => $this->features], JSON_THROW_ON_ERROR));
        }
    };
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));
    $db->setDatabaseName($storePath);
    try {
        return $request();
    } finally {
        $db->setDatabaseName($original);
    }
}

describe('a successful unregister', function (): void {
    it('requires signed checkout evidence when a legacy Instance has no starting commit', function (bool $hasGit): void {
        $this->route->targets()->delete();
        $this->route->delete();
        $this->process->delete();
        $this->schedule->delete();
        $this->sqlite->delete();
        $this->instance->forceFill(['starting_commit' => null])->save();
        if (! $hasGit) {
            (new Filesystem)->deleteDirectory($this->checkout.'/.git');
        }
        $this->node->accessibleNodes()->attach($this->node);

        $reads = $this->mock(NodeReadBus::class);
        $checkout = $this->checkout;
        $reads->shouldReceive('readAll')->andReturnUsing(static fn (int $node, array $orders): array => array_map(
            static function (SignedExecutorOrder $order) use ($node, $checkout, $hasGit): array {
                $body = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
                $path = $body['input']['path'];
                $facts = match (true) {
                    $path === $checkout && ($body['input']['resolve'] ?? false) => ['state' => 'present', 'resolved_path' => $checkout],
                    $path === '/' || $path === $checkout || ($hasGit && $path === $checkout.'/.git') => ['state' => 'present', 'type' => 'directory', 'uid' => 1000],
                    default => ['state' => 'absent'],
                };

                return ['status' => 'output', 'action' => 'file.read', 'operation' => $order->operation,
                    'target' => (string) $node, 'stdout' => json_encode($facts, JSON_THROW_ON_ERROR)];
            }, $orders,
        ));

        $response = withUnregisterExecutor($this->root.'/worker.sqlite', ['file.read', 'file.ensure'],
            ['file.read_root', 'file.read_resolve', 'file.ensure.path_guard'],
            fn () => $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
                ->postJson("/api/v1/instances/{$this->instance->id}/unregister"));

        if (! $hasGit) {
            $response->assertConflict()->assertJsonPath('error.code', 'instance.removal_conflict')
                ->assertJsonPath('error.details.reason', 'checkout_ownership_unverified');
            expect($this->instance->fresh()->status)->toBe(InstanceState::Active)
                ->and(InstanceRemoval::query()->count())->toBe(0)
                ->and(Operation::query()->count())->toBe(0)
                ->and($this->scheduleCalls->count())->toBe(0);

            return;
        }

        $response->assertStatus(202);
        $operation = Operation::query()->findOrFail($response->json('data.id'));
        $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
        expect($removal->members()->sole()->starting_commit)->toBeNull()
            ->and(data_get($operation->state, 'engine.owner'))->toBe('rust')
            ->and(data_get($removal->native_intent, 'rust_unregister.binding.commitless_checkout'))->toBe($checkout)
            ->and($this->instance->fresh()->starting_commit)->toBeNull();

        $intent = $removal->native_intent;
        $now = now()->getTimestampMs();
        $state = $operation->state;
        $state['engine'] = [...$state['engine'], 'started_ms' => $now, 'finished_ms' => $now,
            'receipt_outcome' => ['status' => 'succeeded']];
        $operation->update(['state' => $state, 'status' => OperationStatus::Running, 'started_at' => now()]);
        DB::table('operation_engine_steps')->where('operation_id', $operation->id)->update(['status' => 'done']);
        app(InstanceUnregisterProjection::class)->applyReceipt($operation);
        expect($operation->fresh()->status)->toBe(OperationStatus::Succeeded)
            ->and($removal->fresh()->status)->toBe(InstanceRemovalStatus::Completed)
            ->and($removal->fresh()->native_intent)->toBe($intent)
            ->and($removal->fresh()->unregister_progress)->toBe(['complete' => ['hibernation']])
            ->and($this->instance->fresh())->toBeNull()
            ->and(is_dir($checkout))->toBeTrue();
    })->with(['verified legacy checkout' => [true], 'empty directory with no checkout evidence' => [false]]);

    it('checks Process unit-specific drop-ins before recording an unregister', function (bool $foreign): void {
        $this->route->targets()->delete();
        $this->route->delete();
        $this->schedule->delete();
        $this->node->accessibleNodes()->attach($this->node);
        $unit = "orbit-process-{$this->process->id}-worker.service";
        $path = '/etc/systemd/system/'.$unit;
        $typeWide = '/run/systemd/system/service.d/zzz-lxc-service.conf';
        $unitSpecific = $foreign ? $path.'.d/override.conf' : '';

        $this->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(
            static fn (int $node, array $orders): array => array_map(
                static function (SignedExecutorOrder $order) use ($node, $path, $typeWide, $unitSpecific): array {
                    $body = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
                    $facts = match (true) {
                        $body['action'] === 'systemd.unit.read' => ['fragment_path' => $path, 'load_state' => 'loaded',
                            'unit_file_state' => 'disabled', 'active_state' => 'active', 'drop_in_paths' => trim("$typeWide $unitSpecific"),
                            'unit_drop_in_paths' => $unitSpecific],
                        $body['input']['path'] === $path => ['state' => 'present', 'owner_matches' => true,
                            'sha256' => str_repeat('a', 64), 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
                        $body['input']['path'] === '/' => ['state' => 'present', 'type' => 'directory'],
                        default => ['state' => 'absent'],
                    };

                    return ['status' => 'output', 'action' => $body['action'], 'operation' => $order->operation,
                        'target' => (string) $node, 'stdout' => json_encode($facts, JSON_THROW_ON_ERROR)];
                }, $orders,
            ),
        );
        $response = withUnregisterExecutor($this->root.'/worker.sqlite',
            ['file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'systemd.manager.ensure'],
            ['file.read_root', 'file.ensure.path_guard', 'file.ensure.absent_link_revision', 'file.read.owner_line', 'file.read_entries',
                'systemd.unit.read_effective', 'systemd.unit.read_unit_drop_ins', 'systemd.unit.strict_parity', 'systemd.unit.ensure_reset_failed',
                'systemd.unit.ensure_preserve_enabled', 'systemd.manager.ensure_force'],
            fn () => $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
                ->postJson("/api/v1/instances/{$this->instance->id}/unregister"));

        if ($foreign) {
            $response->assertConflict()->assertJsonPath('error.code', 'instance.removal_conflict');
            expect($this->instance->fresh()->status)->toBe(InstanceState::Active)
                ->and(InstanceRemoval::query()->count())->toBe(0)
                ->and(Operation::query()->count())->toBe(0);
        } else {
            $response->assertStatus(202);
            $operation = Operation::query()->findOrFail($response->json('data.id'));
            $steps = data_get($operation->state, 'engine.receipt_plan.steps');
            expect(data_get($operation->state, 'engine.owner'))->toBe('rust')
                ->and($steps["process-{$this->process->id}-check-unit-0"]['expect'])->toMatchArray(['unit_drop_in_paths' => ''])
                ->and($steps["process-{$this->process->id}-verify-unit-0"]['expect'])->toMatchArray(['unit_drop_in_paths' => '']);
        }
    })->with(['type-wide drop-in' => [false], 'foreign unit-specific drop-in' => [true]]);

    it('checks keyed and legacy Process environment filenames against the observed bytes', function (string $runtime, string $filename): void {
        $this->route->targets()->delete();
        $this->route->delete();
        $this->schedule->delete();
        $this->node->accessibleNodes()->attach($this->node);
        $process = $this->process->id;
        $environment = ['PROOF_ENV' => 'proof-value'];
        $this->process->update(['runtime' => $runtime, 'runtime_config' => ['environment' => $environment]]);
        $docker = $runtime === 'docker';
        $content = $docker ? app(ProcessLifecycleInput::class)->dockerEnvironment($environment)
            : '# Orbit Process '.$process."\n".str_repeat("PROOF_ENV=\"proof-value\"\n", 1500);
        $digest = hash('sha256', $content);
        $folder = '/etc/orbit/processes/'.$process;
        $path = match ($filename) {
            'keyed' => ProcessRuntimeDigest::environmentPath($process, $content),
            'legacy' => $folder.'/'.$digest.'.env',
            default => ProcessRuntimeDigest::environmentPath($process, $content."changed\n"),
        };
        $revision = ['sha256' => $digest, 'uid' => 0, 'gid' => 0, 'mode' => '0600'];
        $sealed = new ArrayObject;
        $this->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(
            static fn (int $node, array $orders): array => array_map(
                static function (SignedExecutorOrder $order) use ($node, $process, $path, $folder, $revision, $content, $sealed, $docker): array {
                    $body = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
                    $input = $body['input'];
                    $facts = match (true) {
                        $body['action'] === 'systemd.unit.read' => ['load_state' => 'not-found', 'fragment_path' => '',
                            'unit_file_state' => '', 'unit_drop_in_paths' => ''],
                        $body['action'] === 'docker.container.read' => ['id' => str_repeat('b', 64), 'labels' => [
                            'orbit.managed' => 'true', 'orbit.container.kind' => 'process', 'orbit.process.id' => (string) $process,
                        ]],
                        $input['path'] === $folder => ['state' => 'present', 'type' => 'directory', 'uid' => 0,
                            'listing' => ['state' => 'names', 'names' => [basename($path)], 'truncated' => false]],
                        $input['path'] === $path => ['state' => 'present', 'type' => 'file', 'owner_matches' => true, ...$revision],
                        $input['path'] === '/' => ['state' => 'present', 'type' => 'directory'],
                        default => ['state' => 'absent'],
                    };
                    if (isset($input['seal_to'])) {
                        expect($input['path'])->toBe($path)
                            ->and($input['guard']['uid'])->toBe(0);
                        $offset = $input['content']['offset'];
                        $sealed->append($offset);
                        $range = substr($content, $offset, $input['content']['length']);
                        unset($facts['owner_matches']);
                        $facts['size'] = strlen($content);
                        $facts['content'] = ['offset' => $offset, 'length' => strlen($range),
                            'sealed' => base64_encode(sodium_crypto_box_seal($range, base64_decode($input['seal_to'])))];
                    } elseif (($input['path'] ?? null) === $path) {
                        // A systemd receipt still needs the Process marker in addition to the name.
                        expect($input['owner_line'] ?? null)->toBe($docker ? null : '# Orbit Process '.$process);
                    }

                    return ['status' => 'output', 'action' => $body['action'], 'operation' => $order->operation,
                        'target' => (string) $node, 'stdout' => json_encode($facts, JSON_THROW_ON_ERROR)];
                }, $orders,
            ),
        );
        $response = withUnregisterExecutor($this->root.'/worker.sqlite',
            ['file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'systemd.manager.ensure', 'docker.container.ensure', 'docker.container.read'],
            ['file.read_root', 'file.ensure.path_guard', 'file.ensure.absent_link_revision', 'file.read.owner_line', 'file.read_entries',
                'systemd.unit.read_effective', 'systemd.unit.read_unit_drop_ins', 'systemd.unit.strict_parity', 'systemd.unit.ensure_reset_failed',
                'systemd.unit.ensure_preserve_enabled', 'systemd.manager.ensure_force', 'docker.container.expected_id',
                'docker.container.stop_expected', 'docker.container.read_presence', ...($docker || $filename === 'legacy' ? [] : ['file.read_sealed_guard'])],
            fn () => $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
                ->postJson("/api/v1/instances/{$this->instance->id}/unregister"));
        expect($sealed->getArrayCopy())->toBe($docker || $filename === 'legacy' ? [] : [0, 32768]);
        if ($filename === 'foreign') {
            $response->assertConflict()->assertJsonPath('error.code', 'instance.removal_conflict');
            expect($this->instance->fresh()->status)->toBe(InstanceState::Active)
                ->and(InstanceRemoval::query()->count())->toBe(0)
                ->and(Operation::query()->count())->toBe(0);

            return;
        }

        $response->assertStatus(202);
        $operation = Operation::query()->findOrFail($response->json('data.id'));
        $steps = data_get($operation->state, 'engine.receipt_plan.steps');
        expect(data_get($operation->state, 'engine.owner'))->toBe('rust')
            ->and($steps['process-'.$process.'-remove-file-'.($docker ? 1 : 2)]['input'])->toMatchArray([
                'path' => $path, 'state' => 'absent', 'from_revision' => $revision,
            ]);
    })->with(['systemd', 'docker'])->with(['keyed', 'legacy', 'foreign']);

    it('admits a historical checkout whose recorded starting commit matches its repository', function (): void {
        $this->route->targets()->delete();
        $this->route->delete();
        $this->process->delete();
        $this->schedule->delete();
        $this->sqlite->delete();

        $git = fn (array $args): string => trim((new Symfony\Component\Process\Process(
            ['git', '-C', $this->checkout, ...$args],
        ))->mustRun()->getOutput());
        $git(['init', '--initial-branch=main']);
        $git(['remote', 'add', 'origin', $this->project->repository_url]);
        $git(['add', 'README.md']);
        $git(['-c', 'user.name=Orbit Fixture', '-c', 'user.email=orbit@example.test', 'commit', '--no-gpg-sign', '-m', 'Initial checkout']);
        $commit = $git(['rev-parse', 'HEAD']);
        $this->instance->forceFill(['starting_commit' => $commit])->save();

        $this->node->accessibleNodes()->attach($this->node);
        $response = ($this->executor)(fn () => $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
            ->postJson("/api/v1/instances/{$this->instance->id}/unregister"));

        $response->assertStatus(202);
        $operation = Operation::query()->findOrFail($response->json('data.id'));
        $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
        expect($removal->members()->sole()->starting_commit)->toBe($commit);
        ($this->terminal)($operation, 'succeeded');
        expect($this->instance->fresh())->toBeNull()->and($git(['rev-parse', 'HEAD']))->toBe($commit);
    });

    it('deletes the Instance with its Route, Process, Schedule, auto-deploy and environment records, and keeps the checkout folder', function (): void {
        $operation = ($this->unregister)();
        expect($this->scheduleCalls->getArrayCopy())->toBe([$this->schedule->id]);
        $removal = InstanceRemoval::query()->findOrFail($operation->input['removal_id']);
        expect($operation->kind)->toBe('instance.unregister')
            ->and($removal->kind)->toBe(InstanceRemovalKind::Unregister)
            ->and($this->instance->fresh()->status)->toBe(InstanceState::Removing)
            ->and($this->route->fresh()->status)->toBe(RouteStatus::Retiring)
            ->and(RoutePublicationHolds::nodes($operation))->toBe([$this->node->id])
            ->and(data_get($operation->state, 'engine.owner'))->toBe('rust')
            ->and($operation->state)->not->toHaveKey('swamp_start');

        ($this->terminal)($operation, 'succeeded');

        expect($operation->fresh()->status)->toBe(OperationStatus::Succeeded)
            ->and($operation->fresh()->result)->toMatchArray(['removed' => true])
            ->and(Instance::query()->find($this->instance->id))->toBeNull()
            ->and(Route::query()->find($this->route->id))->toBeNull()
            ->and(Process::query()->find($this->process->id))->toBeNull()
            ->and(Schedule::query()->find($this->schedule->id))->toBeNull()
            ->and(DatabaseConnection::query()->find($this->sqlite->id))->toBeNull()
            ->and(DB::table('instance_environment_values')->where('instance_id', $this->instance->id)->exists())->toBeFalse()
            ->and(DB::table('instance_deployments')->where('instance_id', $this->instance->id)->exists())->toBeFalse()
            ->and($removal->fresh()->status)->toBe(InstanceRemovalStatus::Completed)
            // The recorded checkout and its files stay as they were.
            ->and(is_dir($this->checkout))->toBeTrue()
            ->and(file_get_contents($this->checkout.'/README.md'))->toBe("kept\n")
            ->and(file_get_contents($this->checkout.'/.env'))->toBe("APP_NAME=fixture\n")
            ->and(file_get_contents($this->checkout.'/.git/HEAD'))->toBe("ref: refs/heads/main\n");
    });

    it('holds its Route Nodes exclusively until the signed withdrawal settles', function (): void {
        $operation = ($this->unregister)();
        expect(DB::table('route_publication_holds')->where('operation_id', $operation->id)->pluck('node_id')->all())->toBe([$this->node->id])
            ->and(DB::table('route_withdrawal_holds')->where('operation_id', $operation->id)->count())->toBe(0);
        ($this->terminal)($operation, 'succeeded');
        expect(DB::table('route_publication_holds')->where('operation_id', $operation->id)->count())->toBe(0)
            ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->route_withdrawn_at)->not->toBeNull();
    });

    it('answers the API with the Operation, records the removal in the activity, and replays a key after the Instance is gone', function (): void {
        $this->node->accessibleNodes()->attach($this->node);
        $call = fn (string $key) => $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
            ->postJson("/api/v1/instances/{$this->instance->id}/unregister", [], ['Idempotency-Key' => $key]);

        $first = ($this->executor)(fn () => $call('unregister-key'))->assertStatus(202)->assertJsonPath('data.kind', 'instance.unregister')
            ->assertJsonPath('data.target_id', $this->instance->id);
        $operation = Operation::query()->findOrFail($first->json('data.id'));
        expect(Activity::query()->where('command', 'instance:unregister')->sole()->properties['removal']['id'] ?? null)->toBe($operation->id);

        ($this->terminal)($operation, 'succeeded');
        expect(Instance::query()->find($this->instance->id))->toBeNull();

        // The Instance is gone; the same key still finds its Node through the Operation and returns the same Operation.
        $call('unregister-key')->assertStatus(202)->assertJsonPath('data.id', $operation->id);
        $call('another-key')->assertNotFound();
        expect(Operation::query()->where('kind', 'instance.unregister')->count())->toBe(1);
    });
    it('requires an access grant to the Instance Node, before and after the Instance is gone', function (): void {
        $other = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'stranger', 'status' => 'active', 'platform' => 'linux',
            'wireguard_ip' => '10.44.0.77', 'public_ssh_host' => '10.44.0.77', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-stranger-key']));
        $call = fn (Node $caller) => $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
            ->postJson("/api/v1/instances/{$this->instance->id}/unregister", [], ['Idempotency-Key' => 'stranger-key']);

        $call($other)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        expect(Operation::query()->count())->toBe(0)->and($this->scheduleCalls->count())->toBe(0);

        $this->node->accessibleNodes()->attach($this->node);
        $operation = Operation::query()->findOrFail(($this->executor)(fn () => $call($this->node))->assertStatus(202)->json('data.id'));
        ($this->terminal)($operation, 'succeeded');
        $call($other)->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    });
    it('starts through the destructive MCP tool instance-unregister', function (): void {
        $this->node->accessibleNodes()->attach($this->node);
        $tools = collect(ToolManifest::default()->definitions())->keyBy('name');
        $definition = $tools->get('instance-unregister');
        $tool = new ApiOperationTool($definition, app(ApiDispatcher::class));
        expect($definition->method)->toBe('POST')->and($definition->startsOperation)->toBeTrue()
            ->and($tool->toArray()['annotations'])->toMatchArray(['readOnlyHint' => false, 'destructiveHint' => true])
            // The marker comes from the OpenAPI document: every DELETE, and only the listed POSTs.
            ->and($tools->get('instance-destroy')->destructive)->toBeTrue()
            ->and($tools->get('instance-restore')->destructive)->toBeFalse();

        $response = ($this->executor)(fn () => $tool->handle(new McpRequest(['instance' => $this->instance->id]),
            HttpRequest::create('/mcp', 'POST', server: ['REMOTE_ADDR' => $this->node->wireguard_ip])));
        $operation = json_decode((string) $response->content(), true, flags: JSON_THROW_ON_ERROR)['operation'];

        expect($operation)->toMatchArray(['kind' => 'instance.unregister', 'target_id' => $this->instance->id])
            ->and($this->instance->fresh()->status)->toBe(InstanceState::Removing);
    });
});

it('binds only Route and runtime cleanup actions', function (): void {
    $operation = ($this->unregister)();
    $steps = data_get($operation->state, 'engine.receipt_plan.steps');
    $actions = array_unique(array_column($steps, 'action'));
    expect(app(DirectOperation::class)->receiptOnly($operation->kind))->toBeTrue()
        ->and($actions)->toContain('config.apply', 'http.probe', 'file.read')
        ->and(array_diff($actions, ['config.apply', 'http.probe', 'file.read', 'systemd.unit.read', 'systemd.manager.ensure']))->toBe([]);
});

describe('Route firewall withdrawal', function (): void {
    beforeEach(function (): void {
        $this->node->update(['lan_ip' => '192.0.2.10']);
        $this->swamp->update(['lan_ip' => '192.0.2.11']);
        $this->routeSites = fn (string $domain): array => [
            new DevelopmentSite($this->node->id, $this->node->wireguard_ip, 'workload', '', '', null, $domain),
            new DevelopmentSite($this->swamp->id, $this->swamp->wireguard_ip, 'router', '', '', null, $domain,
                upstreamAddresses: [$this->node->lan_ip]),
        ];
        $this->untaggedLan = ['route' => false, 'action' => 'allow', 'source' => '192.0.2.11',
            'destination' => 'any', 'port' => '443', 'protocol' => 'tcp', 'comment' => ''];
        $this->firewallPlan = function (array $rules, Closure $plan, bool $nft = false): mixed {
            $reads = $this->mock(NodeReadBus::class);
            $reads->shouldReceive('readAll')->andReturnUsing(static fn (int $id, array $orders): array => array_map(
                static function (SignedExecutorOrder $order) use ($id, $rules, $nft): array {
                    $body = json_decode(base64_decode(explode('.', $order->wire)[0]), true, flags: JSON_THROW_ON_ERROR);
                    $facts = $body['action'] === 'file.read'
                        ? ($nft ? ['state' => 'present', 'type' => 'file', 'size' => 4, 'content' => ['base64' => base64_encode("nft\n")]] : ['state' => 'absent'])
                        : ['rules' => $rules[$body['input']['comment_prefix']] ?? []];

                    return ['status' => 'output', 'action' => $body['action'], 'operation' => $order->operation,
                        'target' => (string) $id, 'stdout' => json_encode($facts, JSON_THROW_ON_ERROR)];
                }, $orders));

            return withUnregisterExecutor($this->root.'/firewall-worker.sqlite', ['file.read', 'ufw.rule.list', 'ufw.ensure_rule'],
                ['file.read_content', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'ufw.rule.list_untagged', 'ufw.ensure_rule_untagged_input'], $plan);
        };
    });

    it('keeps the publisher LAN rule until the last Route withdraws', function (): void {
        $departing = ($this->routeSites)('departing.example.test');
        $sibling = ($this->routeSites)('sibling.example.test');
        ($this->firewallPlan)(['' => [$this->untaggedLan]], function () use ($departing, $sibling): void {
            $firewall = app(InstanceUnregisterFirewall::class);
            $shared = $firewall->plan($this->node, collect([...$departing, ...$sibling]), collect($sibling), [41 => 'departing.example.test'], false);
            $last = $firewall->plan($this->node, collect($departing), collect(), [41 => 'departing.example.test'], false);
            expect($shared)->toBe(['retain' => [], 'retire' => []])
                ->and(array_column($last['retire'], 'input'))->toBe([[...$this->untaggedLan, 'ensure' => 'absent']]);
        });
    });

    it('keeps a shared allowance when the departing checkout published a Route-specific rule', function (): void {
        $comment = 'orbit:route-41-lan';
        $labelled = [...$this->untaggedLan, 'destination' => $this->node->lan_ip, 'comment' => $comment];
        $departing = ($this->routeSites)('departing.example.test');
        $sibling = ($this->routeSites)('sibling.example.test');
        $plan = ($this->firewallPlan)([$comment => [$labelled]], fn () => app(InstanceUnregisterFirewall::class)
            ->plan($this->node, collect([...$departing, ...$sibling]), collect($sibling), [41 => 'departing.example.test'], false));

        expect(array_column($plan['retain'], 'input'))->toBe([[...$this->untaggedLan, 'ensure' => 'present']])
            ->and(array_column($plan['retire'], 'input'))->toBe([[...$labelled, 'ensure' => 'absent']]);
    });

    it('retains the Ingress role rules when a public site survives and refuses a foreign tuple with an owned comment', function (): void {
        $rule = ['route' => false, 'action' => 'allow', 'source' => 'any', 'destination' => 'any',
            'port' => '80', 'protocol' => 'tcp', 'comment' => 'orbit:ingress-http'];
        $sibling = new DevelopmentSite($this->node->id, $this->node->wireguard_ip, 'sibling', '', '', null, 'sibling.example.test', publicListener: true);
        ($this->firewallPlan)(['orbit:ingress-' => [$rule, [...$rule, 'port' => '8443', 'comment' => 'orbit:ingress-foreign']]], function () use ($rule, $sibling): void {
            $firewall = app(InstanceUnregisterFirewall::class);
            expect($firewall->plan($this->node, collect([$sibling]), collect([$sibling]), [], true))->toBe(['retain' => [], 'retire' => []])
                ->and(array_column($firewall->plan($this->node, collect(), collect(), [], true)['retire'], 'input'))
                ->toEqual([[...$rule, 'ensure' => 'absent']]);
        });
        expectUnregisterRefusal(fn () => ($this->firewallPlan)(['orbit:ingress-' => [[...$rule, 'port' => '8443']]],
            fn () => app(InstanceUnregisterFirewall::class)->plan($this->node, collect(), collect(), [], true)), 'instance.removal_conflict');
    });

    it('refuses before recording when a required Node uses a different firewall backend', function (): void {
        $departing = ($this->routeSites)('departing.example.test');
        expectUnregisterRefusal(fn () => ($this->firewallPlan)(['' => [$this->untaggedLan]],
            fn () => app(InstanceUnregisterFirewall::class)->plan($this->node, collect($departing), collect(), [41 => 'departing.example.test'], false),
            nft: true), 'instance.executor_unavailable');
        expect(Operation::query()->count())->toBe(0)->and(InstanceRemoval::query()->count())->toBe(0);
    });
});

describe('refusals before any change', function (): void {
    beforeEach(function (): void {
        $this->unchanged = function (): void {
            expect($this->scheduleCalls->count())->toBe(0)->and(Operation::query()->count())->toBe(0)->and(InstanceRemoval::query()->count())->toBe(0)
                ->and($this->instance->fresh()->status)->toBe(InstanceState::Active)
                ->and($this->route->fresh()->status)->toBe(RouteStatus::Active);
        };
    });

    it('refuses a container Instance', function (): void {
        $this->node->forceFill(['instance_bridge' => '10.253.0.0/24'])->save();
        $this->instance->runtime()->create(['node_id' => $this->node->id, 'incus_project' => 'orbit-instances',
            'container_name' => 'instance-'.$this->instance->id, 'bridge_address' => '10.253.0.2',
            'runtime_version' => 'v1', 'agent_version' => 'v1', 'power_state' => 'running']);

        expectUnregisterRefusal($this->unregister, 'instance.unregister_container');
        ($this->unchanged)();
    });

    it('refuses an Instance that owns a database on a Database server', function (): void {
        $server = Process::query()->create(['owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => 'mysql',
            'runtime' => 'docker', 'runtime_config' => ['image' => 'mysql:8.4'], 'desired_state' => 'running', 'status' => 'active']);
        $databaseServer = DatabaseServer::query()->create(['slug' => 'managed-database', 'driver' => 'mysql', 'node_id' => $this->node->id,
            'process_id' => $server->id, 'tag' => '8.4', 'port' => 3306, 'status' => 'active', 'root_password' => 'fixture-only']);
        DatabaseConnection::query()->create(['slug' => 'owned-mysql', 'driver' => 'mysql', 'host' => '10.44.0.9', 'port' => 3306,
            'database' => 'owned', 'username' => 'owned', 'password' => 'fixture', 'database_server_id' => $databaseServer->id,
            'owner_instance_id' => $this->instance->id]);

        expectUnregisterRefusal($this->unregister, 'instance.unregister_owned_database');
        ($this->unchanged)();
    });

    it('refuses a production Instance', function (): void {
        $production = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'prod-node', 'status' => 'active', 'platform' => 'linux',
            'wireguard_ip' => '10.44.0.10', 'public_ssh_host' => '10.44.0.10', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-prod-key']));
        $production->roles()->create(['role' => RoleName::AppProd, 'status' => 'active']);
        $instance = Instance::query()->create(['project_id' => $this->project->id, 'node_id' => $production->id, 'name' => 'production',
            'checkout_path' => '/home/orbit/apps/production', 'status' => 'active', 'source_layout' => 'checkout', 'root' => 'public']);

        expectUnregisterRefusal(fn () => ($this->unregister)($instance), 'operation.kind_unavailable');
        expect(Operation::query()->count())->toBe(0);
    });

    it('refuses while another lifecycle Operation holds the Instance', function (): void {
        Operation::query()->create(['kind' => 'instance.create', 'target_type' => 'instance', 'target_id' => $this->instance->id,
            'node_id' => $this->node->id, 'lock_key' => 'instance:'.$this->instance->id, 'input' => [], 'status' => OperationStatus::Running,
            'state' => [], 'sequence' => 1, 'attempts' => 0]);

        expectUnregisterRefusal($this->unregister, 'operation.target_busy');
        expect($this->scheduleCalls->count())->toBe(0)->and(InstanceRemoval::query()->count())->toBe(0)->and($this->instance->fresh()->status)->toBe(InstanceState::Active);
    });
});

describe('a removal keeps its kind', function (): void {
    it('converts an incomplete legacy removal while preserving the original Route inventory', function (): void {
        $snapshot = app(StartInstanceDestroyAction::class)->snapshot($this->instance, false, InstanceRemovalKind::Unregister);
        $legacy = app(DirectInstanceDestroyIntent::class)->record($snapshot);
        $removal = InstanceRemoval::query()->findOrFail($legacy['removal_id']);
        $saved = $removal->native_intent;
        $removal->update(['status' => InstanceRemovalStatus::Failed, 'current_step' => InstanceRemovalStep::RouteTargetClear,
            'failed_step' => InstanceRemovalStep::RouteTargetClear, 'error_code' => 'route.withdrawal_failed']);

        $retry = ($this->unregister)();
        expect($retry->input['removal_id'])->toBe($removal->id)
            ->and($removal->fresh()->native_intent)->toBe($saved)
            ->and(data_get($retry->input, 'rust_unregister.binding.routes.ids'))->toBe([$this->route->id])
            ->and(data_get($retry->state, 'engine.owner'))->toBe('rust')
            ->and($retry->state)->not->toHaveKey('swamp_start');

        ($this->terminal)($retry, 'succeeded');
        expect($removal->fresh()->status)->toBe(InstanceRemovalStatus::Completed);
    });

    it('refuses destroy and restore of a failed unregister, and a rerun of unregister finishes it', function (): void {
        $operation = ($this->unregister)();
        ($this->terminal)($operation, 'failed');
        expect($operation->fresh()->error_code)->toBe('instance.removal_incomplete')
            ->and(InstanceRemoval::query()->findOrFail($operation->input['removal_id'])->status)->toBe(InstanceRemovalStatus::Failed)
            ->and($this->instance->fresh()->status)->toBe(InstanceState::Removing)
            ->and(is_dir($this->checkout))->toBeTrue();

        expectUnregisterRefusal(fn () => app(StartInstanceDestroyAction::class)->execute($this->instance->fresh(), true), 'instance.removal_conflict');
        expectUnregisterRefusal(fn () => app(StartInstanceRestoreAction::class)->execute($this->instance->fresh()), 'instance.removal_conflict');

        $retry = ($this->unregister)();
        expect($retry->id)->not->toBe($operation->id)->and($retry->input['removal_id'])->toBe($operation->input['removal_id']);
        ($this->terminal)($retry, 'succeeded');
        expect(Instance::query()->find($this->instance->id))->toBeNull()->and(is_file($this->checkout.'/README.md'))->toBeTrue();
    });

    it('refuses to unregister an Instance whose destroy failed', function (): void {
        $this->app->instance(RemoteProgramRunner::class, Mockery::mock(RemoteProgramRunner::class, fn ($mock) => $mock->shouldReceive('run')
            ->andReturn(new ProgramResult('inspected', ['dependents' => []], ''))));
        $destroy = app(StartInstanceDestroyAction::class)->execute($this->instance, true);
        InstanceRemoval::query()->findOrFail($destroy->input['removal_id'])->update(['status' => InstanceRemovalStatus::Failed,
            'current_step' => InstanceRemovalStep::RuntimeCleanup, 'failed_step' => InstanceRemovalStep::RuntimeCleanup, 'error_code' => 'instance.removal_incomplete']);
        $destroy->update(['status' => OperationStatus::Failed, 'finished_at' => now()]);
        app(RoutePublicationHolds::class)->release($destroy->id);

        expectUnregisterRefusal($this->unregister, 'instance.removal_conflict');
    });
});
