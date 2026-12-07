<?php

declare(strict_types=1);

use App\Data\Operations\OperationData;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleRun;
use App\Domain\Schedules\ScheduleFires;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleRuntimeAccount;
use App\Domain\Schedules\ScheduleRuntimeAccountResolver;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampConnection;
use App\Models\Instance;
use App\Models\InstanceEnvironmentValue;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

afterEach(fn () => app(SwampConnection::class)->release());

it('sizes the Rust schedule.run observe step budget beyond the Schedule timeout and run budget', function (int $timeoutSeconds, int $expectedObserveBudgetMs): void {
    $keypair = sodium_crypto_box_keypair();
    $public = sodium_crypto_box_publickey($keypair);
    $encoded = base64_encode($public);
    $digest = hash('sha256', $public);
    $catalogue = hash_file('sha256', resource_path('agent/schedule-transient-profiles.json'));
    expect($catalogue)->toBeString();

    $signingSeed = str_repeat("\x11", SODIUM_CRYPTO_SIGN_SEEDBYTES);
    $signingKeypair = sodium_crypto_sign_seed_keypair($signingSeed);
    config([
        'orbit.rust_receipt_plans' => ['schedule.run'],
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($signingKeypair)),
    ]);

    RustExecutorFixture::install(
        ['schedule.run.r1'],
        ['account.read', 'machine.boot.read', 'systemd.transient.exec.start', 'systemd.transient.exec.read', 'systemd.transient.exec.stop'],
        [
            'systemd.transient.exec.protected_stdin',
            'systemd.transient.exec.recipient.'.$digest,
            'systemd.transient.exec.catalogue.'.$catalogue,
        ],
        fn (callable $cleanup) => $this->beforeApplicationDestroyed($cleanup),
    );

    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-budget-host', 'platform' => 'linux', 'status' => 'active',
        'wireguard_ip' => '10.44.0.20', 'public_ssh_host' => '10.44.0.20', 'user' => 'orbit',
    ]));
    $node->forceFill(['executor_transient_recipient' => $encoded])->save();

    $schedule = Schedule::query()->create([
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id,
        'name' => 'eprel-nightly', 'calendar' => '0 3 * * *', 'command' => 'php artisan sync',
        'timeout_seconds' => $timeoutSeconds, 'status' => LifecycleStatus::Active, 'desired_timer_state' => 'enabled',
    ]);

    app()->instance(ScheduleRuntimeAccountResolver::class, new class implements ScheduleRuntimeAccountResolver
    {
        public function resolve(Node $node, string $user): ScheduleRuntimeAccount
        {
            return new ScheduleRuntimeAccount($user, $user, '/home/'.$user, '/bin/bash');
        }
    });

    app()->instance(NodeReadBus::class, new class implements NodeReadBus
    {
        public function capabilities(int $node, float $deadline): array
        {
            return ['actions' => [], 'features' => []];
        }

        public function features(int $node, float $deadline): ?array
        {
            return [];
        }

        public function content(int $node, string $content, float $deadline): ?array
        {
            return null;
        }

        public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
        {
            return null;
        }

        public function readAll(int $node, array $orders, float $deadline): array
        {
            return array_map(static function (SignedExecutorOrder $order) use ($node): array {
                $payload = json_decode((string) base64_decode(explode('.', $order->wire, 2)[0], true), true, flags: JSON_THROW_ON_ERROR);
                $action = $payload['action'];
                $stdout = $action === 'machine.boot.read'
                    ? json_encode(['boot_id' => '11111111-2222-3333-4444-555555555555'], JSON_THROW_ON_ERROR)
                    : json_encode(['state' => 'present', 'user' => 'orbit', 'uid' => 1000, 'gid' => 1000, 'group' => 'orbit', 'home' => '/home/orbit'], JSON_THROW_ON_ERROR);

                return ['status' => 'output', 'action' => $action, 'operation' => $order->operation, 'target' => (string) $node, 'stdout' => $stdout];
            }, $orders);
        }
    });

    $input = app(ScheduleOperationAdmission::class)->inputFor($schedule, 'run');
    $operation = app(RustScheduleRun::class)->admit($schedule, $input, 'node_schedules', null);

    expect($operation)->not->toBeNull();
    $observe = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'observe')->firstOrFail();
    expect($operation->state['engine']['budget_seconds'])->toBe($timeoutSeconds + ScheduleFires::MarginSeconds)
        ->and($observe->budget_ms)->toBe($expectedObserveBudgetMs)
        ->and($observe->budget_ms)->toBeGreaterThan(($timeoutSeconds + ScheduleFires::MarginSeconds) * 1000);
})->with([
    'long nightly sync (7200s)' => [7200, (7200 + 120 + 60) * 1000],
    'short schedule (60s)' => [60, (60 + 120 + 60) * 1000],
]);

it('derives schedule.run budget from timeout_seconds when run_budget_seconds is absent and never falls back to 60s', function (): void {
    $fromTimeout = (new Operation)->forceFill([
        'kind' => 'schedule.run', 'attempts' => 1, 'state' => ['swamp_run_id' => 'run-1'],
        'input' => ['id' => '5afdb962-fc7b-47be-b2f7-a3a5a766c7a6', 'timeout_seconds' => 120],
    ]);
    $uncaptured = (new Operation)->forceFill([
        'kind' => 'schedule.run', 'attempts' => 1, 'state' => ['swamp_run_id' => 'run-2'],
        'input' => ['id' => '5afdb962-fc7b-47be-b2f7-a3a5a766c7a6'],
    ]);
    $captured = (new Operation)->forceFill([
        'kind' => 'schedule.run', 'attempts' => 1, 'state' => ['swamp_run_id' => 'run-3'],
        'input' => ['id' => '5afdb962-fc7b-47be-b2f7-a3a5a766c7a6', 'timeout_seconds' => 7200, 'run_budget_seconds' => 7320],
    ]);

    expect(OperationRunBudgets::seconds($fromTimeout))->toBe(240)
        ->and(OperationRunBudgets::seconds($uncaptured))->toBe(300)
        ->and(OperationRunBudgets::seconds($captured))->toBe(7320);
});

it('captures an explicit run_budget_seconds for Rust container schedule.run operations', function (): void {
    config(['orbit.rust_receipt_plans' => ['schedule.container']]);
    RustExecutorFixture::install(
        ['schedule.container.r1'],
        ['incus.instance.read', 'file.ensure', 'systemd.unit.ensure'],
        ['systemd.unit.ensure_at'],
        fn (callable $cleanup) => $this->beforeApplicationDestroyed($cleanup),
    );

    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'container-budget-host', 'platform' => 'linux', 'status' => 'active',
        'wireguard_ip' => '10.44.0.21', 'public_ssh_host' => '10.44.0.21', 'user' => 'orbit',
    ]));
    $node->forceFill(['instance_bridge' => '10.99.0.0/24'])->save();
    NodeRole::query()->create(['node_id' => $node->id, 'role' => 'app-dev', 'status' => 'active']);
    $project = Project::query()->create([
        'name' => 'Container schedule', 'slug' => 'container-schedule',
        'repository_url' => 'https://github.com/example/container-schedule.git', 'php_version' => '8.4',
    ]);
    $instance = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/srv/container-schedule', 'status' => InstanceState::Active, 'provisioning_step' => 'active',
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $instance->id, 'node_id' => $node->id, 'bridge_address' => '10.99.0.2',
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id,
        'runtime_version' => 'test', 'agent_version' => 'test',
        'power_state' => InstanceRuntimePowerState::Running,
    ]);
    $schedule = Schedule::query()->create([
        'target_type' => Instance::class, 'target_id' => $instance->id, 'host_node_id' => $node->id,
        'name' => 'laravel-scheduler', 'calendar' => '* * * * *', 'command' => 'php artisan schedule:run',
        'timeout_seconds' => 300, 'trigger' => ScheduleTrigger::Container, 'status' => LifecycleStatus::Active,
        'desired_timer_state' => 'enabled',
    ]);

    $operation = app(RustContainerSchedule::class)->admit($schedule, $instance, 'run', null, null, false);

    expect($operation->input['run_budget_seconds'] ?? null)->toBe(300)
        ->and($operation->state['engine']['budget_seconds'] ?? null)->toBe(300);
});

it('preserves failed_step and redacted failure detail on Swamp scheduled fires and clears stale timeout detail on late success', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'fire-diag-host', 'platform' => 'linux', 'status' => 'active',
        'wireguard_ip' => '10.44.0.22', 'public_ssh_host' => '10.44.0.22', 'user' => 'orbit',
    ]));
    $project = Project::query()->create([
        'name' => 'Fire diag', 'slug' => 'fire-diag',
        'repository_url' => 'https://github.com/example/fire-diag.git',
    ]);
    $instance = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/srv/fire-diag', 'status' => InstanceState::Active,
    ]));
    InstanceEnvironmentValue::query()->create([
        'instance_id' => $instance->id, 'env_key' => 'API_SECRET', 'env_value' => 'super-secret-token-value',
    ]);
    $schedule = Schedule::query()->create([
        'target_type' => Instance::class, 'target_id' => $instance->id, 'host_node_id' => $node->id,
        'name' => 'sync-job', 'calendar' => '0 3 * * *', 'command' => 'php artisan sync',
        'timeout_seconds' => 120, 'status' => LifecycleStatus::Active, 'desired_timer_state' => 'enabled',
    ]);

    $workflowId = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee';
    $rootRunId = '11111111-2222-4333-8444-555555555555';
    $childRunId = '66666666-7777-4888-8999-aaaaaaaaaaaa';

    $replies = [
        ['data' => [
            'id' => $rootRunId, 'workflowId' => $workflowId, 'workflowName' => 'schedule-'.$schedule->id,
            'status' => 'failed', 'startedAt' => '2026-12-07T00:00:00Z', 'completedAt' => '2026-12-07T00:00:02Z',
            'tags' => ['orbit_node_id' => (string) $node->id, 'orbit_target_type' => 'instance_schedules', 'orbit_target_id' => (string) $instance->id],
            'jobs' => [['steps' => [['name' => 'Run the Schedule', 'status' => 'failed', 'error' => 'child workflow failed']]]],
        ]],
        ['data' => ['results' => [['runId' => $childRunId]]]],
        ['data' => [
            'id' => $childRunId, 'workflowName' => 'task-command-run', 'status' => 'failed',
            'jobs' => [['steps' => [[
                'name' => 'Run the command', 'status' => 'failed',
                'error' => 'exec failed on 1/1 host(s): target (exit 7) super-secret-token-value',
            ]]]],
        ]],
    ];

    $socket = new class($replies) implements WebSocketClient
    {
        private bool $open = false;

        /** @var array<string,mixed> */
        private array $last = [];

        /** @param list<array<string,mixed>> $replies */
        public function __construct(private array $replies) {}

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
        {
            $this->open = true;
        }

        public function send(array $message): void
        {
            $this->last = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            return [['id' => $this->last['id'], 'type' => $this->last['type'], 'payload' => array_shift($this->replies) ?? []]];
        }

        public function close(): void
        {
            $this->open = false;
        }

        public function isConnected(): bool
        {
            return $this->open;
        }
    };
    app()->instance(WebSocketClient::class, $socket);
    app(SwampConnection::class)->release();
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.read_token' => 'read-token']);

    expect(app(SwampCommandStep::class)->projectScheduleFire($workflowId, $rootRunId))->toBeTrue();

    $operation = Operation::query()->where('idempotency_key', 'schedule-fire:'.$rootRunId)->firstOrFail();
    $data = OperationData::fromModel($operation);
    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('schedule.run_failed')
        ->and($operation->failed_step)->toBe('Run the command')
        ->and($operation->result)->toBe(['error_code' => 'schedule.run_failed'])
        ->and($data->error)->toBe([
            'code' => 'schedule.run_failed',
            'detail' => 'exec failed on 1/1 host(s): target (exit 7) [REDACTED]',
            'stderr_recorded' => false,
        ]);

    // A late native success replacing an earlier operation.timed_out mark clears stale failed_step and native_failure.
    $lateRunId = 'bbbbbbbb-cccc-4ddd-8eee-ffffffffffff';
    $timedOut = Operation::query()->create([
        'kind' => 'schedule.run', 'idempotency_key' => 'schedule-fire:'.$lateRunId,
        'target_type' => 'instance_schedules', 'target_id' => $instance->id, 'node_id' => $node->id,
        'input' => ['id' => $schedule->id, 'node_id' => $node->id, 'run_budget_seconds' => 240],
        'state' => ['native_failure' => ['failed_step' => 'Run the command', 'detail' => 'The Operation exceeded its 240-second run budget.', 'stderr_recorded' => false]],
        'status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out', 'failed_step' => 'Run the command',
        'sequence' => 2, 'attempts' => 1, 'triggered_by' => 'schedule',
        'started_at' => now()->subMinutes(5), 'finished_at' => now()->subMinute(),
    ]);

    app(ScheduleFires::class)->record($schedule->id, [
        'id' => $lateRunId, 'workflowId' => $workflowId, 'status' => 'succeeded',
        'startedAt' => '2026-12-07T01:00:00Z', 'completedAt' => '2026-12-07T01:03:00Z',
        'tags' => ['orbit_node_id' => (string) $node->id, 'orbit_target_type' => 'instance_schedules', 'orbit_target_id' => (string) $instance->id],
    ], ['ready' => true]);

    $timedOut->refresh();
    expect($timedOut->status)->toBe(OperationStatus::Succeeded)
        ->and($timedOut->error_code)->toBeNull()
        ->and($timedOut->failed_step)->toBeNull()
        ->and(OperationData::fromModel($timedOut)->error)->toBeNull();
});
