<?php

declare(strict_types=1);

use App\Actions\Processes\CreateProcessAction;
use App\Data\Processes\AddProcessData;
use App\Domain\Agents\AgentStateView;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessOperationSecrets;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\ProcessTargetType;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Operations\StartsOperation;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Infrastructure\Engine\UnitStability;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Activity;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use Illuminate\Database\QueryException;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

const ProcessCreateActions = RustProcessLifecycle::CreateActions;
const ProcessCreateFeatures = [...RustProcessLifecycle::CreateFeatures, UnitStability::Feature];

beforeEach(function (): void {
    Queue::fake();
    $this->executor = RustExecutorFixture::install(['process.create.r1'], ProcessCreateActions, ProcessCreateFeatures, $this->beforeApplicationDestroyed(...));
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fingerprint',
    ]));
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
});

function processCreateData(Node $node, bool $start = false, array $environment = []): AddProcessData
{
    return new AddProcessData(ProcessTargetType::Node, $node->id, 'worker', ProcessRuntime::Systemd,
        ['/usr/bin/sleep', 'infinity'], null, null, $environment, [], [], 'never', $start);
}

function processContainerData(Node $node, bool $start = false, array $environment = []): AddProcessData
{
    return new AddProcessData(ProcessTargetType::Node, $node->id, 'cache', ProcessRuntime::Docker,
        ['redis-server'], 'redis:7', '/data', $environment, ['127.0.0.1:6390:6379'], [['source' => 'cache-data', 'target' => '/data', 'read_only' => false]], 'always', $start);
}

/** The executor of a Node that can create Process containers. */
function processContainerExecutor(RustExecutorFixture $executor): void
{
    $executor->actions = [...ProcessCreateActions, ...RustProcessLifecycle::ContainerActions];
    $executor->features = [...ProcessCreateFeatures, ...RustProcessLifecycle::ContainerFeatures];
}

function processApiCaller(Node $target): Node
{
    $caller = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'operator', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.9',
        'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $caller->accessibleNodes()->attach($target);

    return $caller;
}

it('routes only a Node-owned plain systemd create to the executor', function (array $process, array $input, bool $engine): void {
    $model = new Process(['runtime' => 'systemd', 'runtime_config' => $process['runtime_config'] ?? ['command' => ['/bin/true']]]);
    $model->owner_type = $process['owner_type'] ?? Node::class;
    $model->owner_id = 7;
    $model->source_definition_id = $process['source_definition_id'] ?? null;
    $base = ['node_id' => 7, 'runtime' => 'systemd', 'variant' => 'systemd', 'on_demand' => false, 'desired' => 'stopped', 'vite' => null];

    expect(RustProcessLifecycle::engineCreate($model, [...$base, ...$input]))->toBe($engine);
})->with([
    'Node systemd, stopped' => [[], [], true],
    'Node systemd, started' => [[], ['desired' => 'running'], true],
    'Node docker' => [[], ['runtime' => 'docker', 'variant' => 'docker'], true],
    'docker with a mismatched variant' => [[], ['runtime' => 'docker', 'variant' => 'systemd'], false],
    'Instance owner (slices B, C)' => [['owner_type' => 'instance'], [], false],
    'Gateway release host unit' => [[], ['container' => ['release' => 'r1']], false],
    'Instance container' => [[], ['container' => ['instance_id' => 3]], false],
    'Vite plan' => [[], ['vite_plan' => ['listener' => []]], false],
    'host Vite' => [[], ['variant' => 'vite', 'vite' => ['path' => '/x']], false],
    'preset' => [['runtime_config' => ['command' => ['/bin/true'], 'preset' => 'vp-dev']], [], false],
    'Project definition' => [['source_definition_id' => 4], [], false],
    'managed environment (AI Router collector)' => [['runtime_config' => ['command' => ['/bin/true'], 'environment' => ['TOKEN' => 'x']]], [], true],
    'on demand' => [[], ['on_demand' => true], false],
    'retired runtime' => [[], ['retired_runtime' => 'docker'], false],
    'another Node' => [[], ['node_id' => 8], false],
]);

it('admits a Node systemd create as one Rust receipt plan with no Swamp start', function (bool $start): void {
    $operation = app(CreateProcessAction::class)->admit(processCreateData($this->node, $start));
    $process = Process::query()->sole();
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('action', 'name')->all();

    expect($operation->kind)->toBe('process.create')
        ->and($operation->lock_key)->toBe('process:'.$process->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine']['receipt_plan']['kind'])->toBe('process.create')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($operation->input['desired'])->toBe($start ? 'running' : 'stopped')
        ->and($process->status)->toBe(LifecycleStatus::Provisioning)
        ->and($steps['check-account'])->toBe('account.read')
        ->and($steps['publish-unit'])->toBe('file.ensure')
        ->and(array_key_exists('final-stop', $steps))->toBe(! $start)
        ->and(array_key_exists('second-stability-read', $steps))->toBe($start)
        ->and(array_key_exists('check-mount', $steps))->toBe($start);
    Queue::assertNothingPushed();
})->with(['stopped' => [false], 'started' => [true]]);

it('refuses with process.executor_unavailable and records nothing when the executor cannot run the create', function (string $gap): void {
    match ($gap) {
        'worker without the plan' => $this->executor->plans = [],
        'Node without the owner-line guard' => $this->executor->features = array_values(array_diff(ProcessCreateFeatures, ['file.ensure.owner_line'])),
        'Node without an action' => $this->executor->actions = array_values(array_diff(ProcessCreateActions, ['account.read'])),
    };

    try {
        app(CreateProcessAction::class)->admit(processCreateData($this->node));
        $this->fail('The create was admitted.');
    } catch (ResourceOperationException $error) {
        expect([$error->errorCode, $error->status])->toBe(['process.executor_unavailable', 409]);
    }
    expect(Process::query()->count())->toBe(0)->and(Operation::query()->count())->toBe(0);
})->with(['worker without the plan', 'Node without the owner-line guard', 'Node without an action']);

/** Ends the admitted plan as the Rust worker would: each step's status, the run's outcome, then the Gateway's settlement. */
function processCreateSettle(Operation $operation, string $status, ?string $failedStep = null, ?string $code = null): Operation
{
    foreach (OperationEngineStep::query()->where('operation_id', $operation->id)->get() as $step) {
        $step->forceFill($step->name === $failedStep ? ['status' => 'failed', 'error_code' => $code] : ['status' => $failedStep === null ? 'done' : 'pending'])->save();
    }
    $engine = $operation->state['engine'];
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'engine' => [...$engine,
        'started_ms' => (int) now()->subSecond()->getTimestampMs(), 'finished_ms' => (int) now()->getTimestampMs(),
        'receipt_outcome' => ['status' => $status, ...($failedStep === null ? [] : ['failed_step' => $failedStep])]]]])->save();
    app(RustReceiptSettlement::class)->apply($operation->id);

    return $operation->refresh();
}

it('settles a stopped create from its receipt: the Process becomes active and inactive', function (): void {
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node)), 'succeeded');

    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'inactive'])
        ->and(Process::query()->sole()->status)->toBe(LifecycleStatus::Active);
});

it('names a unit file that is not this Process\'s own process.unit_foreign', function (): void {
    Event::fake([RecordBroadcast::class]);
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node)), 'failed', 'publish-unit', 'file.owner_mismatch');
    $process = Process::query()->sole();

    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('process.unit_foreign')
        ->and($process->status)->toBe(LifecycleStatus::Failed)
        ->and($process->error_code)->toBe('process.unit_foreign');
    expect($operation->input['created'])->toBeTrue();
    Event::assertDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->type === RecordEventType::ProcessStatus
        && $event->id === $process->id && $event->data['id'] === $process->id
        && $event->data['status'] === 'failed' && $event->data['error_code'] === 'process.unit_foreign'
        && $event->data['runtime_status'] === 'unknown');
    Event::assertNotDispatched(RecordBroadcast::class, fn (RecordBroadcast $event): bool => $event->type === RecordEventType::ProcessCreated);
});

it('names any other failed step operation.native_failed', function (): void {
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node, true)), 'failed', 'second-stability-read', 'systemd.unit_unexpected');

    expect($operation->error_code)->toBe('operation.native_failed')
        ->and(Process::query()->sole()->status)->toBe(LifecycleStatus::Failed);
});

it('keeps a Database Server container off the executor create', function (): void {
    $process = Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => 'pg', 'runtime' => 'docker',
        'runtime_config' => ['image' => 'postgres:17', 'command' => ['postgres']], 'restart_policy' => 'always', 'desired_state' => 'running',
        'status' => 'provisioning',
    ]));
    $input = ['node_id' => $this->node->id, 'runtime' => 'docker', 'variant' => 'docker', 'on_demand' => false, 'desired' => 'running', 'vite' => null];
    expect(RustProcessLifecycle::engineCreate($process, $input))->toBeTrue();

    DatabaseServer::withoutEvents(fn () => DatabaseServer::query()->create(['slug' => 'fixture-postgres', 'driver' => 'pgsql',
        'node_id' => $this->node->id, 'process_id' => $process->id, 'tag' => '18', 'port' => 5434, 'root_password' => 'fixture-only', 'status' => 'active']));
    expect(RustProcessLifecycle::engineCreate($process, $input))->toBeFalse();
});

it('admits a Node container create: pull by tag, a labelled create from the pulled digest, then the desired state', function (bool $start): void {
    processContainerExecutor($this->executor);
    $operation = app(CreateProcessAction::class)->admit(processContainerData($this->node, $start));
    $process = Process::query()->sole();
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()->keyBy('name');
    $spec = fn (string $name): array => $operation->state['engine']['receipt_plan']['steps'][$name];

    expect($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($steps->keys()->all())->toBe($start
            ? ['pull-image', 'create-container', 'first-container-read', 'second-container-read']
            : ['pull-image', 'create-container', 'stop-container', 'verify-container'])
        ->and($spec('pull-image')['input']['image'])->toBe('redis:7')
        ->and($spec('create-container')['input_from'])->toBe(['step' => 'pull-image', 'field' => 'reference', 'target' => 'image'])
        ->and($spec('create-container')['input'])->not->toHaveKey('image')
        ->and($spec('create-container')['input']['labels'])->toBe([
            'orbit.managed' => 'true', 'orbit.container.kind' => 'process', 'orbit.process.id' => (string) $process->id,
            'orbit.process.spec' => $operation->input['spec'],
        ])
        ->and($spec('create-container')['input']['name'])->toBe('orbit-process-'.$process->id.'-cache')
        ->and($spec('create-container')['input']['restart'])->toBe('always')
        ->and($spec('create-container')['input']['working_directory'])->toBe('/data')
        ->and($spec('create-container'))->not->toHaveKey('seal_environment')
        // The worker takes a JSON answer only from a write with a receipt expectation, and it must stay a JSON object.
        ->and(json_decode((string) DB::table('operations')->where('id', $operation->id)->value('state'))->engine->receipt_plan->steps->{'pull-image'}->receipt_expect)->toEqual(new stdClass)
        ->and(json_decode((string) DB::table('operations')->where('id', $operation->id)->value('state'))->engine->receipt_plan->steps->{'create-container'}->receipt_expect)->toEqual(new stdClass)
        ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('success', 'name')->only(['pull-image', 'create-container'])->all())
        ->toEqual(['pull-image' => 'output', 'create-container' => 'output']);
    if ($start) {
        expect($spec('second-container-read')['expect_from'])->toBe(['step' => 'create-container', 'field' => 'started_at'])
            ->and($spec('first-container-read')['expect_from'])->toBe(['step' => 'create-container', 'field' => 'started_at'])
            ->and($spec('second-container-read')['delay_ms'])->toBe(UnitStability::DelayMs);
    } else {
        expect($spec('stop-container')['input_from'])->toBe(['step' => 'create-container', 'field' => 'id', 'target' => 'expected_id'])
            ->and($spec('verify-container')['expect'])->toBe(['status' => 'exited']);
    }
    Queue::assertNothingPushed();
})->with(['stopped' => [false], 'started' => [true]]);

it('seals a container environment into the create order and never into the Operation', function (): void {
    processContainerExecutor($this->executor);
    $this->node->forceFill(['executor_database_recipient' => base64_encode(sodium_crypto_box_publickey(sodium_crypto_box_keypair()))])->saveQuietly();
    $operation = app(CreateProcessAction::class)->admit(processContainerData($this->node, environment: ['REDIS_PASSWORD' => 'synthetic-secret']));
    $create = $operation->state['engine']['receipt_plan']['steps']['create-container'];

    expect($create['seal_environment'])->toBeTrue()
        ->and(json_encode([$operation->state, $operation->input, OperationEngineStep::query()->where('operation_id', $operation->id)->get()->toArray()]))
        ->not->toContain('synthetic-secret');
});

it('keeps the Process environment out of the stored fingerprint and preserves keyed conflicts', function (bool $updating): void {
    processContainerExecutor($this->executor);
    $this->node->forceFill(['executor_database_recipient' => base64_encode(sodium_crypto_box_publickey(sodium_crypto_box_keypair()))])->saveQuietly();
    $secret = 'synthetic-process-environment';
    $path = '/api/v1/processes';
    $body = ['target_type' => 'node', 'target_id' => $this->node->id, 'name' => 'cache',
        'runtime' => 'docker', 'image' => 'redis:7', 'command' => ['redis-server']];
    $target = [];
    if ($updating) {
        $process = $this->node->processes()->create([
            'name' => 'cache', 'runtime' => 'docker',
            'runtime_config' => ['image' => 'redis:7', 'command' => ['redis-server'], 'environment' => ['REDIS_PASSWORD' => 'previous-fixture-value']],
            'restart_policy' => 'never', 'desired_state' => 'running', 'status' => 'active',
        ]);
        expect(app(ProcessOperationAdmission::class)->inputFor($process, 'start'))->not->toHaveKey('spec');
        $path .= '/'.$process->id;
        $target = ['process' => $process->id];
        $body = [];
    }

    $this->withServerVariables(['REMOTE_ADDR' => processApiCaller($this->node)->wireguard_ip])
        ->withHeader('Idempotency-Key', 'process-environment');
    $send = fn (array $input) => $updating ? $this->patchJson($path, $input) : $this->postJson($path, $input);
    $input = [...$body, 'environment' => ['REDIS_PASSWORD' => $secret]];
    $first = $send($input)->assertAccepted();
    $operation = Operation::query()->sole();
    expect($operation->input['desired'])->toBe($updating ? 'running' : 'stopped');
    $fingerprints = app(OperationRequestFingerprint::class);
    $withoutEnvironment = $body === [] ? '{}' : json_encode($body, JSON_THROW_ON_ERROR);
    $expected = $fingerprints->make(null, null, $target, $withoutEnvironment, new StartsOperation($operation->kind));
    $oldFingerprint = $fingerprints->make(null, null, $target, json_encode($input, JSON_THROW_ON_ERROR), new StartsOperation($operation->kind));

    expect($operation->idempotency_fingerprint)->toBe($expected)->not->toBe($oldFingerprint)
        ->and(json_encode($operation->getAttributes(), JSON_THROW_ON_ERROR))->not->toContain($secret, $oldFingerprint)
        ->and($operation->toArray())->not->toHaveKey('idempotency_secret_verifier');
    $first->assertJsonPath('data.id', $operation->id)->assertDontSee($secret);
    $process = Process::query()->sole();
    $docker = app(DockerProcessRenderer::class);
    $placement = app(ProcessTargetResolver::class)->forInstallation($process);
    $spec = $docker->specHash($process, $placement);
    $first->assertJsonPath('data.input.spec', $spec);
    expect($spec)->not->toBe($docker->legacySpecHash($process, $placement));
    $this->getJson('/api/v1/operations/'.$operation->id)->assertOk()->assertJsonPath('data.input.spec', $spec);

    $assertReplay = function () use ($send, $input, $body, $operation, $secret): void {
        $send($input)->assertAccepted()->assertJsonPath('data.id', $operation->id)->assertDontSee($secret);
        $send([...$body, 'environment' => ['REDIS_PASSWORD' => 'different-synthetic-value']])
            ->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
    };
    $assertReplay();

    $migration = require database_path('migrations/2027_04_08_000001_protect_process_idempotency_verifiers.php');
    $migration->down();
    expect(DB::table('operations')->value('idempotency_fingerprint'))->toBe($oldFingerprint);
    $migration->up();
    expect($operation->refresh()->idempotency_fingerprint)->toBeNull()
        ->and(json_encode($operation->getAttributes(), JSON_THROW_ON_ERROR))->not->toContain($secret, $oldFingerprint);
    $assertReplay();

    $invalidSecret = 'synthetic-invalid-environment';
    $this->withHeader('Idempotency-Key', 'invalid-environment');
    $send([...$body, 'environment' => $invalidSecret])->assertUnprocessable()->assertDontSee($invalidSecret);

    expect(Operation::query()->count())->toBe(1)
        ->and(Activity::query()->get()->toJson())->not->toContain($secret, 'different-synthetic-value', $invalidSecret);
})->with(['create' => false, 'update' => true]);

it('masks Process environment bindings in SQL errors', function (): void {
    DB::unprepared("CREATE TRIGGER reject_process_insert BEFORE INSERT ON processes BEGIN SELECT RAISE(ABORT, 'test failure'); END");
    $this->withServerVariables(['REMOTE_ADDR' => processApiCaller($this->node)->wireguard_ip])->withoutExceptionHandling();

    try {
        $this->postJson('/api/v1/processes', [
            'target_type' => 'node', 'target_id' => $this->node->id, 'name' => 'cache',
            'runtime' => 'docker', 'image' => 'redis:7', 'command' => ['redis-server'],
            'environment' => ['REDIS_PASSWORD' => 'synthetic-process-environment'],
        ]);
        $this->fail('The database trigger did not reject the write.');
    } catch (QueryException $error) {
        expect($error->getMessage())->toContain('test failure')->not->toContain('synthetic-process-environment');
    }
});

it('refreshes an installed systemd environment path on update while controls use the installed unit', function (): void {
    $process = $this->node->processes()->create([
        'name' => 'collector', 'runtime' => 'systemd', 'restart_policy' => 'never', 'desired_state' => 'running',
        'working_directory' => '/home/orbit',
        'status' => 'active', 'runtime_config' => ['command' => ['/bin/true'], 'environment' => ['TOKEN' => 'fixture-value']],
    ]);
    $admission = app(ProcessOperationAdmission::class);
    $renderer = app(SystemdProcessRenderer::class);
    $target = app(ProcessTargetResolver::class)->forInstallation($process);
    $legacy = $renderer->render($process, $target, legacyEnvironmentPath: true);
    $oldHash = hash('sha256', $legacy);
    $process->forceFill(['systemd_activation_hash' => $oldHash])->save();
    $control = $admission->inputFor($process, 'start');
    expect($control)->not->toHaveKeys(['content_hash', 'activation_pending'])
        ->and($process->refresh()->systemd_activation_hash)->toBe($oldHash);

    $this->withServerVariables(['REMOTE_ADDR' => processApiCaller($this->node)->wireguard_ip]);
    $response = $this->patchJson('/api/v1/processes/'.$process->id, ['command' => ['/bin/true']])->assertAccepted();
    $operation = Operation::query()->sole();
    $content = $renderer->render($process->refresh(), $target);
    $hash = hash('sha256', $content);
    expect($operation->input['activation_pending'])->toBeTrue()
        ->and($operation->input['desired'])->toBe('running')
        ->and($content)->not->toContain($renderer->environmentPath($process, $target, legacy: true))
        ->and($hash)->not->toBe($oldHash)
        ->and($process->systemd_activation_hash)->toBe($oldHash);
    $response->assertJsonPath('data.input.content_hash', $hash);
    $url = '/api/v1/operations/'.$operation->id;
    $this->getJson($url)->assertOk()->assertJsonPath('data.input.content_hash', $hash);

    $input = $operation->input;
    unset($input['keyed_runtime_digest']);
    $input['content_hash'] = $oldHash;
    $operation->update(['input' => $input]);
    expect(app(ProcessOperationSecrets::class)->materialFor($process, $target, $input)->value['content'])->toBe($legacy);
    $this->getJson($url)->assertOk()->assertJsonMissingPath('data.input.content_hash');
});

it('refuses a container create with process.executor_unavailable when the Node cannot pull by tag', function (): void {
    processContainerExecutor($this->executor);
    $this->executor->actions = array_values(array_diff($this->executor->actions, ['docker.image.pull']));

    try {
        app(CreateProcessAction::class)->admit(processContainerData($this->node));
        $this->fail('The create was admitted.');
    } catch (ResourceOperationException $error) {
        expect([$error->errorCode, $error->status])->toBe(['process.executor_unavailable', 409]);
    }
    expect(Process::query()->count())->toBe(0)->and(Operation::query()->count())->toBe(0);
});

it('names a container at the Process name that is not its own process.container_foreign', function (): void {
    processContainerExecutor($this->executor);
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processContainerData($this->node)), 'failed', 'create-container', 'docker.container_exists');

    expect($operation->error_code)->toBe('process.container_foreign')
        ->and(Process::query()->sole()->error_code)->toBe('process.container_foreign');
});

it('settles a stopped container create as exited', function (): void {
    processContainerExecutor($this->executor);
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processContainerData($this->node)), 'succeeded');

    expect($operation->result)->toBe(['ready' => true, 'state' => 'exited'])
        ->and(Process::query()->sole()->status)->toBe(LifecycleStatus::Active);
});

it('writes a managed systemd environment sealed into a root-only folder it removes only when it was absent before', function (): void {
    $keys = sodium_crypto_box_keypair();
    $this->node->forceFill(['executor_database_recipient' => base64_encode(sodium_crypto_box_publickey($keys))])->saveQuietly();
    $environment = "# Orbit Process 7\nTOKEN=\"synthetic-secret\"\n";
    $path = ProcessRuntimeDigest::environmentPath(7, $environment);
    $sealed = (new ReflectionMethod(RustProcessLifecycle::class, 'sealEnvironment'))->invoke(null, $path, $environment, sodium_crypto_box_publickey($keys));
    $plan = RustProcessLifecycle::create('orbit-process-7-collector.service', 7, "[Unit]\nX-Orbit-Process-ID=7\n", true, [], 'orbit', $sealed);

    expect(array_keys($plan))->toBe(['check-account', 'check-mount', 'read-environment-folder', 'ensure-environment-folder', 'write-environment', 'remove-environment-folder',
        'publish-unit', 'load-unit-file', 'apply-unit', 'activate-unit-file', 'first-stability-read', 'second-stability-read', 'verify-unit', 'clear-reload-marker'])
        ->and($plan['ensure-environment-folder']['input'])->toBe(['path' => '/etc/orbit/processes/7', 'state' => 'directory', 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0700']])
        ->and($plan['write-environment']['action'])->toBe('file.sealed.ensure')
        ->and($plan['write-environment']['input']['path'])->toBe($path)
        ->toMatch('~^/etc/orbit/processes/7/[0-9a-f]{64}\.env$~')->not->toContain(hash('sha256', $environment))
        ->and($plan['write-environment']['input']['owner'])->toBe(['user' => 'root', 'group' => 'root', 'mode' => '0600'])
        ->and(sodium_crypto_box_seal_open(base64_decode($plan['write-environment']['input']['sealed']), $keys))->toBe($environment)
        ->and(json_encode($plan))->not->toContain('synthetic-secret')
        ->and($plan['remove-environment-folder'])->toMatchArray(['cleanup_only' => true, 'cleanup_after' => 'ensure-environment-folder',
            'when' => ['step' => 'read-environment-folder', 'expect' => ['state' => 'absent']]])
        ->and($plan['read-environment-folder'])->toBe(['action' => 'file.read', 'input' => ['path' => '/etc/orbit/processes/7'], 'observe' => true]);
});

it('refuses a managed systemd environment with process.executor_unavailable when the Node has no recipient key', function (): void {
    $process = Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $this->node->id, 'name' => 'collector', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['/bin/true'], 'environment' => ['TOKEN' => 'x']], 'restart_policy' => 'never', 'desired_state' => 'stopped',
        'status' => 'provisioning',
    ]));
    $this->executor->actions = [...ProcessCreateActions, RustProcessLifecycle::EnvironmentAction];
    $input = ['process_id' => $process->id, 'node_id' => $this->node->id, 'name' => 'orbit-process-'.$process->id.'-collector.service', 'runtime' => 'systemd',
        'variant' => 'systemd', 'on_demand' => false, 'desired' => 'stopped', 'vite' => null];

    expect(fn () => app(RustProcessLifecycle::class)->steps('process.create', $process, $input, false))
        ->toThrow(ResourceOperationException::class, 'cannot run the Process create');
});

it('refuses a container environment with process.executor_unavailable when the Node has no recipient key', function (): void {
    processContainerExecutor($this->executor);

    expect(fn () => app(CreateProcessAction::class)->admit(processContainerData($this->node, environment: ['REDIS_PASSWORD' => 'x'])))
        ->toThrow(ResourceOperationException::class, 'cannot run the Process create');
    expect(Process::query()->count())->toBe(0);
});
