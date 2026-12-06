<?php

declare(strict_types=1);

use App\Actions\Nodes\RemoveNodeAccessAction;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\Power\ExecutorWake;
use App\Domain\Instances\Power\InstanceWake;
use App\Domain\Nodes\NodeAccessRemovalHook;
use App\Domain\Nodes\NodeRemovalHook;
use App\Domain\Nodes\NodeRemovalRecords;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Projects\ProjectType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Jobs\Operations\ProjectExecutorWake;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Operation;
use App\Models\Project;
use Carbon\CarbonImmutable;
use Illuminate\Console\Scheduling\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\Factory as HttpFactory;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Queue;
use Illuminate\Support\Str;
use Illuminate\Testing\TestResponse;
use Orbit\Extensions\Conn\Actions\AdmitConnSessionHoldAction;
use Orbit\Extensions\Conn\Actions\IssueConnPairingAction;
use Orbit\Extensions\Conn\Actions\RegisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Actions\RevokeConnPairingsAction;
use Orbit\Extensions\Conn\Actions\UnregisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Data\RegisterConnEnvironmentData;
use Orbit\Extensions\Conn\Domain\ConnEnvironmentRemoval;
use Orbit\Extensions\Conn\Domain\ConnHeldSessions;
use Orbit\Extensions\Conn\Domain\ConnHeldSessionSweep;
use Orbit\Extensions\Conn\Domain\ConnInstanceLifecycle;
use Orbit\Extensions\Conn\Domain\ConnNodeAccessRemoval;
use Orbit\Extensions\Conn\Domain\ConnNodeRemoval;
use Orbit\Extensions\Conn\Domain\ConnOperationCompletion;
use Orbit\Extensions\Conn\Domain\ConnOwedWork;
use Orbit\Extensions\Conn\Domain\ConnRevocationProjection;
use Orbit\Extensions\Conn\Domain\ConnSessionHoldProjection;
use Orbit\Extensions\Conn\Domain\ConnSessionLifetime;
use Orbit\Extensions\Conn\Domain\RustConnOperations;
use Orbit\Extensions\Conn\Domain\T3AdminSession;
use Orbit\Extensions\Conn\Domain\T3EnvironmentDescriptor;
use Orbit\Extensions\Conn\Domain\T3ServerClient;
use Orbit\Extensions\Conn\Domain\T3ServerException;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnOwedGatewayRevoke;
use Orbit\Extensions\Conn\Models\ConnPairing;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;
use Symfony\Component\Yaml\Yaml;
use Tests\Support\ConnCleanupWorkerFixture;
use Tests\Support\SwampNodeFixture;

use function Pest\Laravel\freezeTime;

uses(LazilyRefreshDatabase::class);

const HeldRun = '3a1f9c2e-7b4d-4e8a-9c61-5d2e8f0a7b13';
const HeldModel = '00000000-0000-4000-8000-000000000009';

beforeEach(function (): void {
    Queue::fake();
    freezeTime();
    app(ExtensionStore::class)->set('conn', true);
    SwampNodeFixture::ensure()->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/fixture-ca', 'swamp.run_token' => 'fixture-token']);
    // Swamp's vault: puts succeed, the held session reads back, deletes are recorded.
    $this->vault = new class implements WebSocketClient
    {
        public array $sent = [];

        public string $session = 'held-session-sentinel';

        private array $last = [];

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void {}

        public function send(array $message): void
        {
            $this->sent[] = $this->last = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            return match ($this->last['type']) {
                'vault.put' => [['id' => $this->last['id'], 'type' => 'vault.put', 'payload' => ['data' => [
                    'vaultName' => $this->last['payload']['vaultName'], 'secretKey' => $this->last['payload']['key'], 'vaultType' => 'local_encryption']]]],
                'vault.read-secret' => [['id' => $this->last['id'], 'type' => 'vault.read-secret', 'payload' => ['data' => [
                    'vaultName' => $this->last['payload']['vaultName'], 'secretKey' => $this->last['payload']['secretKey'], 'vaultType' => 'local_encryption', 'value' => $this->session]]]],
                default => [['id' => $this->last['id'], 'type' => $this->last['type'], 'payload' => ['data' => ['deleted' => true]]]],
            };
        }

        public function close(): void {}

        public function isConnected(): bool
        {
            return true;
        }
    };
    app()->instance(WebSocketClient::class, $this->vault);
    $this->host = heldNode('host', '10.44.1.1');
    $this->host->forceFill(['instance_bridge' => '10.253.1.0/24'])->saveQuietly();
    $this->phone = heldNode('phone', '10.44.0.77');
    NodeAccess::query()->create(['consumer_node_id' => $this->phone->id, 'serving_node_id' => $this->host->id]);
    $this->project = Project::query()->create(['name' => 'Tool', 'slug' => 'tool', 'type' => ProjectType::NodePackage, 'repository_url' => 'https://gitlab.com/example/tool.git',
        'default_branch' => 'main', 'root' => '.', 'source_access' => ProjectSourceAccess::GitHubApp]);
    $this->environment = heldServer($this->project, $this->host, 'fix-login');
});

function heldNode(string $name, string $ip): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key']));
}

function heldServer(Project $project, Node $node, string $name, string $power = 'running'): ConnEnvironment
{
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => $name, 'checkout_path' => '/srv/'.$name, 'status' => InstanceState::Active]);
    InstanceRuntime::query()->create(['node_id' => $node->id, 'power_state' => $power, 'runtime_version' => 'test', 'agent_version' => 'test', 'instance_id' => $instance->id,
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.1.'.($instance->id % 250 + 2), 't3_port' => 3800 + $instance->id, 'container_server' => 't3']);
    $environment = ConnEnvironment::query()->create(['environment_id' => 'env-'.$name, 'label' => 'tool / '.$name, 'url' => 'http://'.$node->wireguard_ip.':'.(3800 + $instance->id),
        'node_id' => $node->id, 'admin_session' => 'private-admin-'.$name, 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);
    $environment->forceFill(['instance_id' => $instance->id])->save();

    return $environment;
}

/** A registered host T3 server of the Node: no Instance, so nothing sleeps or is removed. */
function heldHostServer(Node $node, string $name = 'host'): ConnEnvironment
{
    return ConnEnvironment::query()->create(['environment_id' => 'env-'.$name, 'label' => $name, 'url' => 'http://'.$node->wireguard_ip.':3773',
        'node_id' => $node->id, 'admin_session' => 'private-admin-'.$name, 'admin_session_expires_at' => now()->addDays(20), 'registered_at' => now()]);
}

/** The T3 server at env-host, as registration reads it: it serves env-host and accepts any admin session for 30 days. */
function hostT3Client(): T3ServerClient
{
    return new class implements T3ServerClient
    {
        public function describe(string $baseUrl): T3EnvironmentDescriptor
        {
            return new T3EnvironmentDescriptor('env-host', 'host', '0.0.20');
        }

        public function describes(array $baseUrls, float $timeoutSeconds): array
        {
            return [];
        }

        public function session(string $baseUrl, string $adminSession): T3AdminSession
        {
            return new T3AdminSession($adminSession, CarbonImmutable::now()->addDays(30), ['access:read', 'access:write']);
        }

        public function shell(string $baseUrl, string $adminSession): array
        {
            return [];
        }

        public function shells(array $servers, float $timeoutSeconds): array
        {
            return [];
        }
    };
}

function readHeld(Node $caller, ConnEnvironment $environment): TestResponse
{
    return test()->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->getJson("/api/v1/conn/environments/{$environment->environment_id}/session");
}

/** @return array<string, mixed> */
function heldReceipt(Operation $operation): array
{
    $pairing = $operation->target_id;

    return ['backend' => 'held', 'pairing_id' => $pairing, 'pairing_link_id' => 'link-'.$pairing, 'link_expires_at' => now()->addMinutes(5)->toJSON(),
        'session_expires_at' => now()->addDays(30)->toJSON(),
        'session_ref' => ['vault' => 'orbit-control-inputs', 'key' => 'nckrtl-conn-session-'.HeldModel.'-hold-held-pairing-'.$pairing.'-access_token'],
        'link_ref' => ['vault' => 'orbit-control-inputs', 'key' => 'nckrtl-conn-session-'.HeldModel.'-link-link-pairing-'.$pairing.'-credential']];
}

function endHold(Operation $operation, string $status = 'succeeded', ?string $detail = null): Operation
{
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => HeldRun]])->save();

    return app(ConnSessionHoldProjection::class)->apply($operation->fresh(), ['run_id' => HeldRun, 'status' => $status,
        'started_at' => now()->subSeconds(2)->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['link_key' => heldReceipt($operation)['link_ref']['key'], ...$status === 'succeeded' ? ['held_receipt' => json_encode(heldReceipt($operation), JSON_THROW_ON_ERROR)] : []],
        'failure' => ['detail' => $detail]]);
}

function holdOperation(Node $node, ConnEnvironment $environment): Operation
{
    return Operation::query()->where('kind', 'conn.session_hold')->where('input->caller_node_id', $node->id)
        ->where('input->conn_environment_id', $environment->id)->latest('id')->firstOrFail();
}

/** Ends a revoke as T3 answers it: every selected session revoked. */
function endRevoke(Operation $operation, string $status = 'succeeded', ?string $detail = null): Operation
{
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => HeldRun]])->save();

    return app(ConnRevocationProjection::class)->apply($operation->fresh(), ['run_id' => HeldRun, 'status' => $status,
        'started_at' => now()->subSeconds(2)->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['session_receipt' => json_encode($status === 'succeeded' ? ['valid' => true, 'revoked' => 1] : ['error_code' => $detail], JSON_THROW_ON_ERROR),
            'link_receipt' => '{"valid":true,"completed":[0],"revoked":1}'],
        'failure' => ['detail' => $detail]]);
}

function revokes(): array
{
    return Operation::query()->where('kind', 'conn.pairing_revoke')->orderBy('id')->get()->all();
}

/** Simulate a terminal cleanup before testing what the owed-work loop admits next. */
function endCleanup(Operation $operation, string $status): void
{
    $operation->forceFill(['status' => OperationStatus::from($status), 'lock_key' => null, 'finished_at' => now()])->save();
    $outcome = $status === 'interrupted' ? OperationOutcome::interrupted() : OperationOutcome::failed('conn.revocation_failed');
    app(ConnOperationCompletion::class)->complete($operation, $outcome);
}

function cleanups(): array
{
    return Operation::query()->where('kind', 'conn.gateway_sessions_revoke')->orderBy('id')->get()->all();
}

/**
 * Serve refuses a run whose input breaks its workflow's schema, so the Gateway's input must fit it: required keys present, closed
 * objects without extra keys, list items alike.
 *
 * @param  array<string, mixed>  $schema
 */
function assertFitsWorkflowSchema(mixed $value, array $schema, string $path = 'inputs'): void
{
    if (($schema['type'] ?? null) === 'object') {
        expect($value)->toBeArray("{$path} is an object");
        foreach ($schema['required'] ?? [] as $key) {
            expect(array_key_exists($key, $value))->toBeTrue("{$path}.{$key} is required");
        }
        foreach ($value as $key => $item) {
            $child = $schema['properties'][$key] ?? null;
            expect($child !== null || ($schema['additionalProperties'] ?? true) !== false)->toBeTrue("{$path}.{$key} is not in the workflow schema");
            if (is_array($child)) {
                assertFitsWorkflowSchema($item, $child, "{$path}.{$key}");
            }
        }
    }
    if (($schema['type'] ?? null) === 'array' && isset($schema['items'])) {
        foreach ($value as $index => $item) {
            assertFitsWorkflowSchema($item, $schema['items'], "{$path}[{$index}]");
        }
    }
}

/** @return array<string, mixed> */
function workflowInputs(string $workflow): array
{
    return Yaml::parseFile(base_path("../../swamp/workflows/workflow-operation-{$workflow}.yaml"))['inputs'];
}

describe('the session handle', function (): void {
    it('makes the held session with one Operation, then answers it with no Operation', function (): void {
        $first = readHeld($this->phone, $this->environment)->assertStatus(202)
            ->assertJsonPath('data.kind', 'conn.session_hold')->assertJsonPath('data.target_type', 'conn_pairing');
        // A concurrent first read finds the open Operation.
        readHeld($this->phone, $this->environment)->assertStatus(202)->assertJsonPath('data.id', $first->json('data.id'));
        expect(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe(1);

        $operation = holdOperation($this->phone, $this->environment);
        assertFitsWorkflowSchema(['operation_id' => $operation->id, 'node_id' => 1, 'kind' => $operation->kind, ...Arr::only($operation->input, ['intent', 'execution_secrets'])], workflowInputs('conn-session-hold'));
        // Neither the admin session nor any later secret is in the Operation's input.
        expect(json_encode($operation->input))->not->toContain('private-admin')
            ->and($operation->input['execution_secrets']['admin_session']['key'])->toStartWith('conn-session-hold-');
        $ended = endHold($operation);
        expect($ended->status)->toBe(OperationStatus::Succeeded)
            ->and(json_encode($ended->result))->not->toContain('held-session-sentinel')
            ->and(collect($this->vault->sent)->where('type', 'vault.delete')->pluck('payload.key')->all())->toHaveCount(3)
            ->toContain($operation->input['execution_secrets']['admin_session']['key']);

        $read = readHeld($this->phone, $this->environment)->assertOk()->assertHeader('Cache-Control', 'no-store, private')
            ->assertJsonPath('data.environment_id', 'env-fix-login')->assertJsonPath('data.url', $this->environment->url)
            ->assertJsonPath('data.token_type', 'Bearer')->assertJsonPath('data.access_token', 'held-session-sentinel')
            ->assertJsonPath('data.pairing_id', $operation->target_id);
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
        expect(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe(1)
            ->and($read->json('data.expires_at'))->toBe(now()->addDays(30)->toIso8601String());
        // The session is stored encrypted, never in plain text.
        $raw = DB::table('conn_pairings')->where('id', $operation->target_id)->value('session');
        expect($raw)->not->toBeNull()->not->toContain('held-session-sentinel');
    });

    it('answers the current state to a read that repeats its Idempotency-Key, never a replay of the first 202', function (): void {
        $read = fn () => test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->getJson("/api/v1/conn/environments/{$this->environment->environment_id}/session", ['Idempotency-Key' => 'session-read']);
        $read()->assertStatus(202);
        endHold(holdOperation($this->phone, $this->environment));

        $read()->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('answers only its own Node; a Node without node access gets 403 and starts nothing', function (): void {
        $other = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $other->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        readHeld($other, $this->environment)->assertStatus(202);
        expect(holdOperation($other, $this->environment)->input['caller_node_id'])->toBe($other->id);

        $stranger = heldNode('stranger', '10.44.0.79');
        NodeAccess::query()->create(['consumer_node_id' => $stranger->id, 'serving_node_id' => $stranger->id]);
        readHeld($stranger, $this->environment)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');
        expect(Operation::query()->where('kind', 'conn.session_hold')->where('input->caller_node_id', $stranger->id)->exists())->toBeFalse();
    });

    it('refuses an asleep server without a held session, and answers a held one while asleep', function (): void {
        $asleep = heldServer($this->project, $this->host, 'asleep', 'stopped');
        readHeld($this->phone, $asleep)->assertStatus(409)->assertJsonPath('error.code', 'conn.environment_asleep');

        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'stopped']);
        readHeld($this->phone, $this->environment)->assertOk();
        expect(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe(1);
    });

    it('keeps the outcome of a refused hold final and revokes one of an unknown outcome by its label', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $refused = endHold(holdOperation($this->phone, $this->environment), 'failed', 'conn.redeem_refused');
        expect($refused->error_code)->toBe('conn.redeem_refused')
            ->and(ConnPairing::query()->findOrFail($refused->target_id))->withdrawn_at->toBeNull()->revoked_at->not->toBeNull()
            ->and(revokes())->toBe([])
            // The minted link's key goes on a refused path too, with the admin copy.
            ->and(collect($this->vault->sent)->where('type', 'vault.delete')->pluck('payload.key')->all())
            ->toContain(heldReceipt($refused)['link_ref']['key'], $refused->input['execution_secrets']['admin_session']['key']);

        readHeld($this->phone, $this->environment)->assertStatus(202);
        $unknown = endHold(holdOperation($this->phone, $this->environment), 'failed', 'conn.pairing_outcome_unknown');
        expect($unknown->error_code)->toBe('conn.session_outcome_unknown')
            ->and(ConnPairing::query()->findOrFail($unknown->target_id)->withdrawn_at)->not->toBeNull()
            // The run may have stored the session before it failed: its key goes too.
            ->and(collect($this->vault->sent)->where('type', 'vault.delete')->pluck('payload.key')->all())->toContain(heldReceipt($unknown)['session_ref']['key']);
        $revoke = revokes()[0];
        assertFitsWorkflowSchema(['operation_id' => $revoke->id, 'node_id' => 1, 'kind' => $revoke->kind, ...Arr::only($revoke->input, ['intent', 'execution_secrets'])], workflowInputs('conn-pairing-revoke'));
        expect($revoke->input['pairing_ids'])->toBe([$unknown->target_id])
            ->and($revoke->input['intent']['pairings'][0])->toMatchArray(['id' => $unknown->target_id, 'held' => true]);
        // Nothing of it was on the server: the unmatched revoke settles it.
        endRevoke($revoke, 'failed', 'conn.revocation_unmatched');
        expect(ConnPairing::query()->findOrFail($unknown->target_id))->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    });
});

describe('the session handle refusals and polling', function (): void {
    it('refuses a hold when the Gateway admin session ended or the Instance is being removed', function (): void {
        $this->environment->forceFill(['admin_session_expires_at' => now()->subMinute()])->save();
        readHeld($this->phone, $this->environment)->assertStatus(409)->assertJsonPath('error.code', 'conn.session_expired');

        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();
        // The removal's own records are not the subject; the refusal reads only the status.
        DB::unprepared('DROP TRIGGER instances_removal_status_update');
        $instance = Instance::query()->findOrFail($this->environment->instance_id);
        $instance->update(['status' => InstanceState::Removing]);
        readHeld($this->phone, $this->environment)->assertStatus(409)->assertJsonPath('error.code', 'instance.removal_conflict');
        expect(Operation::query()->where('kind', 'conn.session_hold')->exists())->toBeFalse();
    });

    it('lets its Node follow the hold on the Conn Operation read, and no other Node', function (): void {
        $id = readHeld($this->phone, $this->environment)->assertStatus(202)->json('data.id');
        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])->getJson("/api/v1/conn/operations/{$id}")
            ->assertOk()->assertJsonPath('data.kind', 'conn.session_hold')->assertJsonPath('data.id', $id);

        $other = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $other->id, 'serving_node_id' => $this->host->id]);
        test()->withServerVariables(['REMOTE_ADDR' => $other->wireguard_ip])->getJson("/api/v1/conn/operations/{$id}")->assertNotFound();
    });
});

describe('installed clients', function (): void {
    it('keeps held pairings out of the default pairing list; include_held adds them', function (): void {
        ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit device00',
            'pairing_link_id' => 'device-link', 'expires_at' => now()->addMinutes(5)]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $list = fn (string $query = '') => test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->getJson("/api/v1/conn/environments/env-fix-login/pairings{$query}");

        $default = $list()->assertOk()->json('data');
        expect($default)->toHaveCount(1)->and($default[0]['client_label'])->toBe('phone via Orbit device00')->and($default[0])->not->toHaveKey('held');
        expect(collect($list('?include_held=1')->assertOk()->json('data'))->pluck('held')->all())->toBe([true, false]);
        $list('?include_held=yes')->assertStatus(422);
    });

    it('lets a device renew its own pairing when only a held pairing of its Node was revoked', function (): void {
        ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit device00',
            'pairing_link_id' => 'device-link', 'expires_at' => now()->subDays(25)]);
        ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit held0000',
            'held' => true, 'pairing_link_id' => 'held-link', 'expires_at' => now()->subDay(), 'revoked_at' => now()]);

        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->postJson('/api/v1/conn/environments/env-fix-login/pairings', ['renew' => true])->assertAccepted()->assertJsonPath('data.kind', 'conn.pairing_create');
    });
});

describe('renewal', function (): void {
    it('recovers the same unstarted renewal and stages its vault copy only at native start', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $original = holdOperation($this->phone, $this->environment);
        endHold($original);
        // A renewal admits only a session that ends within the margin.
        ConnPairing::query()->whereKey($original->target_id)->update(['session_expires_at' => now()->addDays(3)]);
        $pairing = ConnPairing::query()->findOrFail($original->target_id);
        $admit = app(AdmitConnSessionHoldAction::class);

        $renewal = $admit->renew($pairing);
        Queue::fake([StartAdmittedSwampRun::class]);
        $retried = $admit->renew($pairing);

        expect($retried->id)->toBe($renewal->id)
            ->and(ConnPairing::query()->count())->toBe(2)
            ->and(collect($this->vault->sent)->where('type', 'vault.put'))->toHaveCount(0);
        Queue::assertPushed(StartAdmittedSwampRun::class, fn (StartAdmittedSwampRun $job): bool => $job->operationId === $renewal->id);
        app(DirectOperation::class)->workflowInputs($retried);
        expect(collect($this->vault->sent)->where('type', 'vault.put'))->toHaveCount(1);
    });

    it('keeps the existing renewal when a duplicate enqueue fails', function (bool $claimed): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $original = holdOperation($this->phone, $this->environment);
        endHold($original);
        // A renewal admits only a session that ends within the margin.
        ConnPairing::query()->whereKey($original->target_id)->update(['session_expires_at' => now()->addDays(3)]);
        $pairing = ConnPairing::query()->findOrFail($original->target_id);
        $admit = app(AdmitConnSessionHoldAction::class);
        $renewal = $admit->renew($pairing);

        Bus::shouldReceive('dispatch')->once()->with(Mockery::type(StartAdmittedSwampRun::class))
            ->andReturnUsing(static function () use ($claimed, $renewal): never {
                if ($claimed) {
                    $renewal->update(['status' => OperationStatus::Running, 'attempts' => 1, 'state' => ['swamp_run_id' => 'fixture-live-renewal']]);
                }

                throw new RuntimeException('private duplicate queue error');
            });

        $retryFailure = null;
        try {
            $admit->renew($pairing);
        } catch (ResourceOperationException $error) {
            $retryFailure = $error;
        }

        expect($renewal->refresh())->status->toBe($claimed ? OperationStatus::Running : OperationStatus::Queued)->error_code->toBeNull()
            ->and($renewal->state['swamp_run_id'] ?? null)->toBe($claimed ? 'fixture-live-renewal' : null)
            ->and($retryFailure?->errorCode)->toBe('swamp.start_enqueue_failed');
    })->with(['still queued' => [false], 'claimed and bound' => [true]]);

    it('leaves the wake hook undelivered until a lost renewal job can be queued again', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $original = holdOperation($this->phone, $this->environment);
        endHold($original);
        $held = ConnPairing::query()->findOrFail($original->target_id);
        $this->travel(29)->days();
        $this->environment->update(['admin_session_expires_at' => now()->addDays(20)]);
        $renewal = app(AdmitConnSessionHoldAction::class)->renew($held);
        $wake = Operation::query()->create([
            'kind' => InstanceWake::Kind, 'target_type' => 'instance', 'target_id' => $this->environment->instance_id,
            'node_id' => $this->environment->node_id, 'input' => [], 'status' => OperationStatus::Succeeded,
            'state' => [ExecutorWake::State => true, ExecutorWake::FollowUpState => 'queued'],
        ]);

        Queue::fake([StartAdmittedSwampRun::class]);
        $bus = Bus::getFacadeRoot();
        Bus::partialMock()->shouldReceive('dispatch')->once()->with(Mockery::type(StartAdmittedSwampRun::class))
            ->andThrow(new RuntimeException('private queue error'));
        try {
            expect(fn () => app()->call([new ProjectExecutorWake($wake->id), 'handle']))
                ->toThrow(ResourceOperationException::class, 'The native workflow start retry could not be queued.');
        } finally {
            Bus::swap($bus);
        }

        expect($wake->refresh()->state)->toMatchArray([ExecutorWake::FollowUpState => 'queued'])
            ->and($wake->state)->not->toHaveKey('wake_executor_projected')
            ->and($renewal->refresh())->status->toBe(OperationStatus::Queued)->error_code->toBeNull();

        app()->call([new ProjectExecutorWake($wake->id), 'handle']);

        Queue::assertPushed(StartAdmittedSwampRun::class, fn (StartAdmittedSwampRun $job): bool => $job->operationId === $renewal->id);
        Queue::assertPushed(StartAdmittedSwampRun::class, 1);
        expect($wake->refresh()->state)->toMatchArray([ExecutorWake::FollowUpState => 'delivered', 'wake_executor_projected' => true])
            ->and(ConnPairing::query()->count())->toBe(2);
    });

    it('renews a held session within seven days of its end with no device online, then revokes the old one', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $old = ConnPairing::query()->where('held', true)->sole();
        expect(app(ConnHeldSessionSweep::class)->run())->toBe([]);

        $this->travel(24)->days();
        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();
        $admitted = app(ConnHeldSessionSweep::class)->run();
        $renewal = holdOperation($this->phone, $this->environment);
        expect($admitted)->toBe([$renewal->id])->and($renewal->input['renews_pairing_id'])->toBe($old->id)
            ->and($renewal->triggered_by)->toBe('schedule');
        // The old session serves until the new one is recorded.
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.pairing_id', $old->id);

        $this->vault->session = 'renewed-held-sentinel';
        endHold($renewal);
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'renewed-held-sentinel')
            ->assertJsonPath('data.pairing_id', $renewal->target_id);
        expect($old->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull();
        $revoke = revokes()[0];
        expect($revoke->input['pairing_ids'])->toBe([$old->id])
            ->and($revoke->input['intent']['pairings'][0])->toMatchArray(['label' => $old->client_label, 'held' => true]);

        endRevoke($revoke);
        expect($old->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    });

    it('skips a sleeping Instance and renews its held sessions at its wake', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'stopped']);
        $this->travel(29)->days();
        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();
        expect(app(ConnHeldSessionSweep::class)->run())->toBe([]);

        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'running']);
        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));
        expect(holdOperation($this->phone, $this->environment)->input['renews_pairing_id'])->not->toBeNull();
    });

    it('runs the held sweep in the hourly renewal tick', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $old = ConnPairing::query()->where('held', true)->sole();
        $this->travel(24)->days();
        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();

        $this->artisan('conn:environments:renew')->assertSuccessful();

        expect(holdOperation($this->phone, $this->environment)->input['renews_pairing_id'])->toBe($old->id);
    });

    it('withdraws and revokes a held session whose Node lost its access another way', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();
        NodeAccess::query()->where('consumer_node_id', $this->phone->id)->delete();

        app(ConnHeldSessionSweep::class)->run();

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
    });

    it('admits a revoke owed on an asleep server at its wake', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $pairing = ConnPairing::query()->where('held', true)->sole();
        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'stopped']);
        $pairing->forceFill(['session' => null, 'withdrawn_at' => now()])->save();
        expect(app(ConnHeldSessionSweep::class)->run())->toBe([]);

        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'running']);
        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$pairing->id]);
    });

    it('renews healthy held sessions before ones whose last renewal failed, so failures never take every slot', function (): void {
        $make = function (int $index, int $days): ConnPairing {
            $node = heldNode('device-'.$index, '10.44.2.'.$index);
            NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $this->host->id]);

            return ConnPairing::query()->create(['node_id' => $node->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'device-'.$index.' via Orbit '.$index,
                'held' => true, 'session' => 'held-'.$index, 'session_expires_at' => now()->addDays($days), 'pairing_link_id' => 'link-'.$index, 'expires_at' => now()->subDays(25)]);
        };
        foreach (range(1, ConnHeldSessionSweep::PerTick) as $index) {
            $failing = $make($index, 1);
            Operation::query()->create(['kind' => 'conn.session_hold', 'target_type' => 'conn_pairing', 'target_id' => 1000 + $index, 'node_id' => SwampNodeFixture::Id,
                'status' => OperationStatus::Failed, 'input' => ['conn_environment_id' => $this->environment->id, 'caller_node_id' => $failing->node_id, 'renews_pairing_id' => $failing->id]]);
        }
        $healthy = $make(ConnHeldSessionSweep::PerTick + 1, 5);

        app(ConnHeldSessionSweep::class)->run();

        expect(Operation::query()->where('kind', 'conn.session_hold')->whereNotIn('status', OperationStatus::terminalValues())->pluck('input')->pluck('renews_pairing_id')->all())
            ->toContain($healthy->id);
    });

    it('clears a session that its hold stored after the withdrawing caller read the row', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $hold = holdOperation($this->phone, $this->environment);
        $stale = ConnPairing::query()->findOrFail($hold->target_id);
        endHold($hold);
        // Its revoke waits for the server, so only the withdrawal clears the session.
        $this->environment->forceFill(['admin_session_expires_at' => now()->subMinute()])->save();

        DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($stale));

        expect(DB::table('conn_pairings')->where('id', $stale->id)->value('session'))->toBeNull();
    });

    it('admits an owed revoke again while the server could not take it', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $pairing = ConnPairing::query()->where('held', true)->sole();
        $pairing->forceFill(['session' => null, 'withdrawn_at' => now()])->save();

        $admitted = app(ConnHeldSessionSweep::class)->run();
        expect($admitted)->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$pairing->id]);
    });
});

describe('revoke and removal', function (): void {
    it('revokes a held pairing by its id, also when a device pairing of the Node was issued within the same five minutes', function (): void {
        ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit device00',
            'pairing_link_id' => 'device-link', 'issue_started_at' => now(), 'expires_at' => now()->addMinutes(5)]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();

        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->postJson('/api/v1/conn/environments/env-fix-login/pairings/revoke', ['pairing_id' => $held->id], ['Idempotency-Key' => 'revoke-held'])
            ->assertAccepted()->assertJsonPath('data.kind', 'conn.pairing_revoke');
        endRevoke(revokes()[0]);
        expect($held->fresh()->revoked_at)->not->toBeNull();
        // The Node keeps its grant, so its next read makes a new held session.
        readHeld($this->phone, $this->environment)->assertStatus(202);
    });

    it('withdraws a session whose revoke by id ended before its first hold, and revokes it again by its id (issue 3540)', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $hold = holdOperation($this->phone, $this->environment);
        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->postJson('/api/v1/conn/environments/env-fix-login/pairings/revoke', ['pairing_id' => $hold->target_id], ['Idempotency-Key' => 'revoke-new'])->assertAccepted();
        $revoke = revokes()[0];
        expect($revoke->input['pairing_ids'])->toBe([$hold->target_id])
            ->and($revoke->input['holding_pairing_ids'])->toBe([$hold->target_id])
            ->and($revoke->input['intent']['pairings'][0])->toMatchArray(['id' => $hold->target_id, 'held' => true]);

        // The revoke read the server before the session existed and ends first; its unmatched answer proves nothing yet.
        endRevoke($revoke, 'failed', 'conn.revocation_unmatched');
        expect(ConnPairing::query()->findOrFail($hold->target_id))->revoked_at->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes())->toHaveCount(1);

        endHold($hold);
        $pairing = ConnPairing::query()->findOrFail($hold->target_id);
        expect($pairing->session)->toBeNull()->and($pairing->withdrawn_at)->not->toBeNull();
        $again = collect(revokes())->last();
        expect(revokes())->toHaveCount(2)->and($again->input['pairing_ids'])->toBe([$hold->target_id])->and($again->input['holding_pairing_ids'])->toBe([]);
        readHeld($this->phone, $this->environment)->assertStatus(202);
        expect(holdOperation($this->phone, $this->environment)->target_id)->not->toBe($hold->target_id);

        // That revoke ran after the hold: its unmatched answer now settles the pairing.
        endRevoke($again, 'failed', 'conn.revocation_unmatched');
        expect(ConnPairing::query()->findOrFail($hold->target_id))->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    });

    it('withdraws a session whose first hold ended before its revoke by id, and revokes it again once that revoke ends', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $hold = holdOperation($this->phone, $this->environment);
        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->postJson('/api/v1/conn/environments/env-fix-login/pairings/revoke', ['pairing_id' => $hold->target_id], ['Idempotency-Key' => 'revoke-new'])->assertAccepted();
        $revoke = revokes()[0];

        // The hold ends while the revoke runs: the handle never serves the session, and its own revoke waits for the server.
        endHold($hold);
        readHeld($this->phone, $this->environment)->assertStatus(202);
        expect(ConnPairing::query()->findOrFail($hold->target_id))->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes())->toHaveCount(1);

        endRevoke($revoke, 'failed', 'conn.revocation_unmatched');
        expect(ConnPairing::query()->findOrFail($hold->target_id))->revoked_at->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$hold->target_id]);
    });

    it('settles a pairing a revoke withdrew during its hold when T3 refused the hold', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $hold = holdOperation($this->phone, $this->environment);
        app(RevokeConnPairingsAction::class)->execute($this->phone, $this->environment, $this->phone, $hold->target_id);
        endRevoke(revokes()[0], 'failed', 'conn.revocation_unmatched');

        endHold($hold, 'failed', 'conn.redeem_refused');
        expect(ConnPairing::query()->findOrFail($hold->target_id))->withdrawn_at->toBeNull()->revoked_at->not->toBeNull()
            ->and(app(ConnHeldSessions::class)->revokeNext($this->environment->id))->toBeNull();
    });

    it('withdraws the session of a hold whose pairing was revoked while it ran', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $hold = holdOperation($this->phone, $this->environment);
        ConnPairing::query()->whereKey($hold->target_id)->update(['revoked_at' => now()]);

        endHold($hold);
        readHeld($this->phone, $this->environment)->assertStatus(202);
        expect(ConnPairing::query()->findOrFail($hold->target_id))->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$hold->target_id]);
    });

    it('keeps revoke-all to the device pairings of the Node, also beside a withdrawn held pairing', function (): void {
        $device = ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit device00',
            'pairing_link_id' => 'device-link', 'issue_started_at' => now()->subDay(), 'expires_at' => now()->subDay()->addMinutes(5)]);
        $held = ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id, 'client_label' => 'phone via Orbit held0000',
            'held' => true, 'withdrawn_at' => now()]);

        test()->withServerVariables(['REMOTE_ADDR' => $this->phone->wireguard_ip])
            ->postJson('/api/v1/conn/environments/env-fix-login/pairings/revoke', [], ['Idempotency-Key' => 'revoke-all'])->assertAccepted();

        $revoke = revokes()[0];
        expect($revoke->input['pairing_ids'])->toBe([$device->id])
            ->and(collect($revoke->input['intent']['pairings'])->pluck('id')->all())->toBe([$device->id]);
        endRevoke($revoke);
        expect($device->fresh()->revoked_at)->not->toBeNull()->and($held->fresh()->withdrawn_at)->not->toBeNull();
    });

    it('settles a held session that an unmatched revoke by its id found gone, so the handle stops answering it', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();
        $revoke = app(RevokeConnPairingsAction::class)->execute($this->phone, $this->environment, $this->phone, $held->id);

        endRevoke($revoke, 'failed', 'conn.revocation_unmatched');

        expect($held->fresh())->revoked_at->not->toBeNull()->session->toBeNull();
        readHeld($this->phone, $this->environment)->assertStatus(202);
    });

    it('starts the next owed revoke of a server when one ends, and settles a withdrawn session past its end', function (): void {
        $make = fn (string $label, array $attributes = []) => ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->environment->id,
            'client_label' => $label, 'held' => true, 'pairing_link_id' => 'link-'.$label, 'issue_started_at' => now(), 'expires_at' => now()->addMinutes(5),
            'session_expires_at' => now()->addDays(20), 'withdrawn_at' => now(), ...$attributes]);
        $first = $make('phone via Orbit first000');
        $second = $make('phone via Orbit second00');
        $ended = $make('phone via Orbit ended000', ['session_expires_at' => now()->subMinute(), 'session' => 'ended-session']);

        app(ConnHeldSessionSweep::class)->run();
        expect(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$first->id])
            ->and($ended->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull()->session->toBeNull();

        endRevoke(revokes()[0]);
        expect(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$second->id]);
    });

    it('withdraws and revokes the held sessions of a Node whose grant is removed', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();

        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
        readHeld($this->phone, $this->environment)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');
    });

    it('withdraws and revokes the held session of an Instance\'s host Node once it loses its last grant', function (): void {
        NodeAccess::query()->create(['consumer_node_id' => $this->host->id, 'serving_node_id' => $this->phone->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->host, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();

        app(RemoveNodeAccessAction::class)->execute($this->host, $this->phone, $this->host);

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
        readHeld($this->host, $this->environment)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');
    });

    it('withdraws, and never renews, the held session of a host Node that lost its last grant another way', function (): void {
        NodeAccess::query()->create(['consumer_node_id' => $this->host->id, 'serving_node_id' => $this->phone->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->host, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();
        $held->forceFill(['session_expires_at' => now()->addDay()])->save();
        NodeAccess::query()->where('consumer_node_id', $this->host->id)->delete();

        app(ConnHeldSessionSweep::class)->run();

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id])
            ->and(Operation::query()->where('kind', 'conn.session_hold')->where('input->renews_pairing_id', $held->id)->exists())->toBeFalse();
    });

    it('records the held-session revoke in the deletion transaction, so a re-added grant before the commit keeps it owed', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();

        DB::transaction(function () use ($held): void {
            app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);
            // The obligation is recorded with the delete; only the native revoke waits for the commit.
            expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
                ->and(revokes())->toBe([]);
            $this->phone->accessibleNodes()->attach($this->host->id);
        });

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
    });

    it('contributes the grant-removal hook', function (): void {
        expect(collect(app()->tagged(NodeAccessRemovalHook::class))->map(fn (object $hook): string => $hook::class)->all())
            ->toContain(ConnNodeAccessRemoval::class);
    });

    it('keeps the held sessions of a deleted Node until their revoke by pairing id ran, also one whose hold still runs', function (): void {
        $laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $laptop->id, 'serving_node_id' => $this->host->id]);
        $second = heldServer($this->project, $this->host, 'second');
        endHold(app(AdmitConnSessionHoldAction::class)->hold($laptop, $this->environment));
        $live = ConnPairing::query()->where('held', true)->sole();
        $running = app(AdmitConnSessionHoldAction::class)->hold($laptop, $second);
        $gateway = SwampNodeFixture::ensure();

        app(NodeRemovalRecords::class)->remove(['node_id' => $laptop->id, 'name' => 'laptop', 'task_vm_id' => null, 'route_ids' => []], [], ['routes' => []]);

        expect(Node::query()->find($laptop->id))->toBeNull()
            ->and($live->fresh())->node_id->toBe($gateway->id)->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(ConnPairing::query()->findOrFail($running->target_id))->node_id->toBe($gateway->id)->withdrawn_at->not->toBeNull();
        // One revoke per server: the live session's now; the running hold's at its end.
        expect(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$live->id]]);
        endHold($running);
        expect(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$live->id], [$running->target_id]])
            ->and(ConnPairing::query()->findOrFail($running->target_id)->session)->toBeNull();

        endRevoke(revokes()[0]);
        expect($live->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    });

    it('logs and keeps no row of a deleted Node when no active Gateway Node can revoke its held sessions', function (): void {
        $laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $laptop->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($laptop, $this->environment));
        SwampNodeFixture::ensure()->roles()->where('role', RoleName::Gateway)->delete();
        Log::spy();

        app(NodeRemovalRecords::class)->remove(['node_id' => $laptop->id, 'name' => 'laptop', 'task_vm_id' => null, 'route_ids' => []], [], ['routes' => []]);

        expect(Node::query()->find($laptop->id))->toBeNull()
            ->and(ConnPairing::query()->where('held', true)->exists())->toBeFalse()
            ->and(revokes())->toBe([]);
        Log::shouldHaveReceived('warning')->once()->with('conn.held_handover_skipped', ['node_id' => $laptop->id, 'pairings' => 1]);
    });

    it('contributes the Node removal hook', function (): void {
        expect(collect(app()->tagged(NodeRemovalHook::class))->map(fn (object $hook): string => $hook::class)->all())
            ->toContain(ConnNodeRemoval::class);
    });

    it('removes the held sessions with their Instance', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));

        DB::transaction(fn () => app(ConnInstanceLifecycle::class)->projectDestroy(Instance::query()->findOrFail($this->environment->instance_id)));

        expect(ConnPairing::query()->where('held', true)->exists())->toBeFalse();
    });

    it('deletes the vault copies of a destroyed server only after the destroy commits', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $start = count($this->vault->sent);
        $deletes = fn (): array => array_values(array_filter(array_slice($this->vault->sent, $start), static fn (array $message): bool => $message['type'] === 'vault.delete'));

        DB::transaction(function () use ($deletes): void {
            app(ConnInstanceLifecycle::class)->projectDestroy(Instance::query()->findOrFail($this->environment->instance_id));
            expect($deletes())->toBe([]);
        });

        expect($deletes())->not->toBe([]);
    });
});

describe('owed work without the hourly tick', function (): void {
    beforeEach(function (): void {
        $this->laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $this->laptop->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->laptop, $this->environment));
        $this->revoked = ConnPairing::query()->where('node_id', $this->phone->id)->sole();
        $this->kept = ConnPairing::query()->where('node_id', $this->laptop->id)->sole();
    });

    it('revokes a removed grant\'s held session by its pairing id and keeps another Node\'s', function (): void {
        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);

        expect(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$this->revoked->id]]);
        endRevoke(revokes()[0]);

        expect($this->revoked->fresh())->revoked_at->not->toBeNull()->session->toBeNull()
            ->and($this->kept->fresh())->revoked_at->toBeNull()->withdrawn_at->toBeNull();
        readHeld($this->phone, $this->environment)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');
        readHeld($this->laptop, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('admits an interrupted revoke again by the same pairing id, as a Gateway restart leaves it', function (): void {
        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);
        endRevoke(revokes()[0], 'interrupted');

        expect(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$this->revoked->id])
            ->and($this->revoked->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();
        endRevoke(revokes()[1]);

        expect($this->revoked->fresh())->revoked_at->not->toBeNull()->and(revokes())->toHaveCount(2);
        readHeld($this->laptop, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('owes a sleeping Instance\'s revoke until its wake, and serves the other Node meanwhile', function (): void {
        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'stopped']);
        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);

        expect(revokes())->toBe([])->and($this->revoked->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull();
        readHeld($this->phone, $this->environment)->assertStatus(403);
        readHeld($this->laptop, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');

        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'running']);
        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$this->revoked->id]);
        endRevoke(revokes()[0]);
        expect($this->revoked->fresh())->revoked_at->not->toBeNull()->and($this->kept->fresh())->revoked_at->toBeNull();
        readHeld($this->laptop, $this->environment)->assertOk();
    });

    it('carries a cleanup that waited for a hold forward from its rows, and admits it once the server is free', function (): void {
        ConnCleanupWorkerFixture::fake();
        $hold = app(AdmitConnSessionHoldAction::class)->hold(heldNode('tablet', '10.44.0.79'), $this->environment);
        $this->environment->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        // The Gateway restarts: only the rows carry the cleanup.
        app()->forgetInstance(ConnHeldSessions::class);

        endHold($hold, 'failed', 'conn.session_outcome_unknown');
        // The failed hold owes its revoke, which takes the server first; the cleanup starts at that revoke's end.
        expect(Operation::query()->where('kind', 'conn.gateway_sessions_revoke')->exists())->toBeFalse()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$hold->target_id]);
        endRevoke(revokes()[0]);

        expect(Operation::query()->where('kind', 'conn.gateway_sessions_revoke')->sole()->input['cleanup_version'])->toBe(2);
    });

    it('admits an interrupted cleanup again for the same revision', function (): void {
        ConnCleanupWorkerFixture::fake();
        $this->environment->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        app(ConnOwedWork::class)->advance($this->environment->id);

        endCleanup(cleanups()[0], 'interrupted');

        expect(cleanups())->toHaveCount(2)->and(cleanups()[1]->input['cleanup_version'])->toBe(2)
            ->and(cleanups()[1]->status)->not->toBe(OperationStatus::Interrupted);
    });
});

describe('the owed work reconcile, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $this->held = ConnPairing::query()->where('held', true)->sole();
    });

    it('runs every five minutes while Conn is on, beside the hourly renewal', function (): void {
        $event = collect(app(Schedule::class)->events())->sole(fn ($event): bool => str_contains((string) $event->command, 'conn:owed-work:advance'));
        expect($event->expression)->toBe('*/5 * * * *')->and($event->filtersPass(app()))->toBeTrue();

        app(ExtensionStore::class)->set('conn', false);
        expect($event->filtersPass(app()))->toBeFalse();
    });

    it('admits a revoke again after a failed one, once the retry window passed', function (): void {
        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);
        // The host is unreachable: T3 never answers the revoke.
        endRevoke(revokes()[0], 'failed', 'conn.revocation_failed');

        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toHaveCount(1);

        // The host reconnects; the next tick past the window revokes the same pairing by its id.
        $this->travel(ConnOwedWork::RetryMinutes + 1)->minutes();
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$this->held->id]);

        endRevoke(revokes()[1]);
        expect($this->held->fresh())->revoked_at->not->toBeNull()->withdrawn_at->toBeNull();
    });

    it('admits a revoke whose after-commit admission a crash lost', function (): void {
        // The withdrawal committed; the Gateway died before its after-commit admission ran.
        $this->held->forceFill(['session' => null, 'withdrawn_at' => now()])->save();

        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$this->held->id]);
    });

    it('admits a revoke owed while the Gateway admin session had ended, once its renewal is recorded', function (): void {
        $this->environment->forceFill(['admin_session_expires_at' => now()->subMinute(), 'renewal_error_code' => 'conn.renewal_failed'])->save();
        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toBe([]);

        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(30), 'renewal_error_code' => null])->save();
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$this->held->id]);
    });

    it('admits a failed cleanup again once the retry window passed', function (): void {
        ConnCleanupWorkerFixture::fake();
        $this->environment->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        endCleanup(cleanups()[0], 'failed');

        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(cleanups())->toHaveCount(1);

        $this->travel(ConnOwedWork::RetryMinutes + 1)->minutes();
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(cleanups())->toHaveCount(2)->and(cleanups()[1]->input['cleanup_version'])->toBe(2);
    });

    it('still revokes a withdrawn session whose end is unknown, however old', function (): void {
        $this->held->forceFill(['session' => null, 'withdrawn_at' => now(), 'session_expires_at' => null, 'created_at' => now()->subDays(45)])->save();

        $this->artisan('conn:owed-work:advance')->assertSuccessful();

        expect($this->held->fresh())->revoked_at->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$this->held->id]);
    });

    it('starts nothing on a sleeping Instance', function (): void {
        InstanceRuntime::query()->where('instance_id', $this->environment->instance_id)->update(['power_state' => 'stopped']);
        $this->held->forceFill(['session' => null, 'withdrawn_at' => now()])->save();

        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(revokes())->toBe([]);
    });
});

describe('held sessions on a registered host server', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
    });

    it('holds and serves a session for a Node with access, and refuses a Node without access or an ended admin session', function (): void {
        readHeld($this->phone, $this->hostServer)->assertStatus(202)->assertJsonPath('data.kind', 'conn.session_hold');
        $hold = holdOperation($this->phone, $this->hostServer);
        expect($hold->input['intent']['url'])->toBe('http://10.44.1.1:3773');
        endHold($hold);

        readHeld($this->phone, $this->hostServer)->assertOk()->assertHeader('Cache-Control', 'no-store, private')
            ->assertJsonPath('data.environment_id', 'env-host')->assertJsonPath('data.url', 'http://10.44.1.1:3773')
            ->assertJsonPath('data.pairing_id', $hold->target_id)->assertJsonPath('data.access_token', 'held-session-sentinel');

        $stranger = heldNode('stranger', '10.44.0.79');
        NodeAccess::query()->create(['consumer_node_id' => $stranger->id, 'serving_node_id' => $stranger->id]);
        readHeld($stranger, $this->hostServer)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');

        $expired = heldHostServer($this->host, 'expired');
        $expired->forceFill(['admin_session_expires_at' => now()->subMinute()])->save();
        readHeld($this->phone, $expired)->assertStatus(409)->assertJsonPath('error.code', 'conn.session_expired');
        expect(Operation::query()->where('kind', 'conn.session_hold')->pluck('input')->pluck('conn_environment_id')->all())->toBe([$this->hostServer->id]);
    });

    it('withdraws and revokes a host held session at once when the Node\'s grant is removed', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();

        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);

        expect($held->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$held->id]]);
        endRevoke(revokes()[0]);
        expect($held->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
        readHeld($this->phone, $this->hostServer)->assertStatus(403)->assertJsonPath('error.code', 'node_access.required');
    });

    it('hands a deleted Node\'s host held session to the Gateway Node and revokes it by its pairing id', function (): void {
        $laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $laptop->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($laptop, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();

        app(NodeRemovalRecords::class)->remove(['node_id' => $laptop->id, 'name' => 'laptop', 'task_vm_id' => null, 'route_ids' => []], [], ['routes' => []]);

        expect($held->fresh())->node_id->toBe(SwampNodeFixture::Id)->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$held->id]]);
    });

    it('admits a host revoke a crash lost, and a failed one again once the retry window passed, from the reconcile', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();
        $held->forceFill(['session' => null, 'withdrawn_at' => now()])->save();

        expect(app(ConnOwedWork::class)->reconcile())->toBe([$this->hostServer->id])
            ->and(revokes())->toHaveCount(1)->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
        endRevoke(revokes()[0], 'failed', 'conn.revocation_failed');

        app(ConnOwedWork::class)->reconcile();
        expect(revokes())->toHaveCount(1);
        $this->travel(ConnOwedWork::RetryMinutes + 1)->minutes();
        app(ConnOwedWork::class)->reconcile();
        expect(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$held->id]);
    });

    it('starts the registration cleanup that waited for a running hold at the hold\'s end', function (): void {
        ConnCleanupWorkerFixture::fake();
        $hold = app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer);
        $this->hostServer->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        app(ConnOwedWork::class)->advance($this->hostServer->id);
        expect(cleanups())->toBe([]);

        endHold($hold);

        expect(cleanups())->toHaveCount(1)->and(cleanups()[0]->input['conn_environment_id'])->toBe($this->hostServer->id)
            ->and(cleanups()[0]->input['cleanup_version'])->toBe(2);
    });

    it('renews a host held session within seven days of its end from the hourly sweep, then revokes the one it replaced', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $old = ConnPairing::query()->where('held', true)->sole();
        expect(app(ConnHeldSessionSweep::class)->run())->toBe([]);

        $this->travel(24)->days();
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();
        $admitted = app(ConnHeldSessionSweep::class)->run();
        $renewal = holdOperation($this->phone, $this->hostServer);
        expect($admitted)->toBe([$renewal->id])->and($renewal->input['renews_pairing_id'])->toBe($old->id);

        $this->vault->session = 'renewed-held-sentinel';
        endHold($renewal);
        readHeld($this->phone, $this->hostServer)->assertOk()->assertJsonPath('data.access_token', 'renewed-held-sentinel');
        expect($old->fresh())->session->toBeNull()->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$old->id]);
    });

    it('admits an owed host revoke from the hourly sweep', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();
        $held->forceFill(['session' => null, 'withdrawn_at' => now()])->save();

        $admitted = app(ConnHeldSessionSweep::class)->run();

        expect($admitted)->toBe([revokes()[0]->id])->and(revokes()[0]->input['pairing_ids'])->toBe([$held->id]);
    });

    it('refuses to unregister a host server while a hold runs, and removes its held sessions once it ended', function (): void {
        $hold = app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer);

        expect(fn () => app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host'))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('operation.target_busy'));

        endHold($hold);
        expect(app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host'))->toBeTrue()
            ->and(ConnPairing::query()->where('held', true)->exists())->toBeFalse();
    });

    it('extends a host server\'s held sessions in place when it registers again on a 0.5.0 server', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();
        $seen = connServer('0.5.0');
        app()->instance(T3ServerClient::class, hostT3Client());

        app(RegisterConnEnvironmentAction::class)->execute($this->host,
            new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', 'private-admin-host-again'));

        expect(collect($seen)->where('path', '/api/auth/clients/extend')->pluck('bearer')->all())->toContain('Bearer held-session-sentinel')
            ->and($held->fresh())->withdrawn_at->toBeNull()->revoked_at->toBeNull()
            ->and($held->fresh()->session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue();
        readHeld($this->phone, $this->hostServer)->assertOk()->assertJsonPath('data.pairing_id', $held->id);
    });
});

it('pre-mints held sessions for the creating profile\'s Nodes that reach a new clone\'s server while the switch is on, and none while it is off', function (bool $on): void {
    config(['orbit.conn.held_session_premint' => $on]);
    $desk = heldNode('desk', '10.44.0.80');
    $away = heldNode('away', '10.44.0.81');
    NodeAccess::query()->create(['consumer_node_id' => $desk->id, 'serving_node_id' => $this->host->id]);
    $profile = ConnProfile::query()->create(['name' => 'conn-lane-test', 'settings' => ['workspaces' => []], 'settings_version' => 1]);
    foreach ([$this->phone, $desk, $away] as $node) {
        ConnProfileBinding::query()->create(['node_id' => $node->id, 'conn_profile_id' => $profile->id]);
    }
    $instance = Instance::query()->create(['project_id' => $this->project->id, 'node_id' => $this->host->id, 'name' => 'new-clone', 'checkout_path' => '/srv/new-clone',
        'status' => InstanceState::SourceResolved]);
    Operation::query()->create(['kind' => 'instance.create', 'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $this->host->id,
        'status' => OperationStatus::Running, 'triggered_by' => 'node:'.$this->phone->id, 'input' => []]);

    DB::transaction(fn () => app(ConnInstanceLifecycle::class)->projectCreate($instance, ['environment_id' => 'env-new-clone', 'label' => 'tool / new-clone',
        'url' => 'http://10.44.1.1:3999', 'server_version' => '0.1.7', 'admin_session' => 'private-admin-new', 'expires_at' => now()->addDays(30)->toJSON()]));

    $environment = ConnEnvironment::query()->where('environment_id', 'env-new-clone')->sole();
    expect(Operation::query()->where('kind', 'conn.session_hold')->where('input->conn_environment_id', $environment->id)->pluck('input')->pluck('caller_node_id')->sort()->values()->all())
        ->toBe($on ? [$this->phone->id, $desk->id] : []);
})->with(['on' => true, 'off' => false]);

/**
 * A Conn Server at `$version` whose extend route answers `$extend`; returns the requests it saw.
 *
 * @param  list<array<string, mixed>>  $clients  the client sessions `GET /api/auth/clients` answers
 */
function connServer(string $version, int $extend = 200, string $reason = '', int $logout = 200, array $clients = [], int $revoke = 200): ArrayObject
{
    $seen = new ArrayObject;
    Http::fake(function (Request $request) use ($seen, $version, $extend, $reason, $logout, $clients, $revoke) {
        $path = parse_url($request->url(), PHP_URL_PATH);
        $seen[] = ['path' => $path, 'body' => $request->data(), 'raw' => $request->body(), 'bearer' => $request->header('Authorization')[0] ?? null];

        return match ($path) {
            '/health' => Http::response(['server' => 'conn-server', 'version' => $version]),
            '/api/auth/clients/extend' => $extend === 200
                ? Http::response(['sessionId' => $request->data()['sessionId'] ?? 'own', 'expiresAt' => now()->addDays(3650)->toJSON()])
                : Http::response(['code' => $reason, 'reason' => $reason], $extend),
            ConnSessionLifetime::SelfRevokeRoute => $logout === 200 ? Http::response(['sessionId' => 'gateway', 'revoked' => true]) : Http::response(['code' => 'unauthorized'], $logout),
            '/api/auth/clients' => Http::response($clients),
            '/api/auth/clients/revoke' => $revoke === 200 ? Http::response(['revoked' => true]) : Http::response(['code' => 'internal'], $revoke),
            default => Http::response([], 404),
        };
    });

    return $seen;
}

function extends_(ArrayObject $seen): array
{
    return array_values(array_map(fn (array $call): ?string => $call['body']['sessionId'] ?? null,
        array_filter($seen->getArrayCopy(), fn (array $call): bool => $call['path'] === '/api/auth/clients/extend')));
}

describe('until-revoked lifetimes, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        $this->laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $this->laptop->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->laptop, $this->environment));
        $this->held = ConnPairing::query()->where('node_id', $this->phone->id)->sole();
        $this->kept = ConnPairing::query()->where('node_id', $this->laptop->id)->sole();
    });

    it('asks every pairing-token request for an until-revoked session, and keeps the 5-minute code', function (): void {
        $intent = holdOperation($this->phone, $this->environment)->input['intent'];

        $body = json_decode($intent['request_body'], true, flags: JSON_THROW_ON_ERROR);
        expect($body['sessionTtl'])->toBe('until-revoked')
            // A Conn Server from 0.7.1 records the session as Orbit-held; an older one ignores the field.
            ->and($body['orbitHeld'])->toBeTrue()
            ->and($this->held->fresh()->expires_at->getTimestamp())->toBe(now()->addMinutes(5)->getTimestamp());
    });

    it('keeps a long-lived session past day 31 on a new server with no renewal and no re-pair', function (): void {
        // A 0.5.0 server answered the hold with its about 10-year end, which the hold stored.
        $this->held->forceFill(['session_expires_at' => now()->addDays(3650)])->save();
        $this->kept->forceFill(['session_expires_at' => now()->addDays(3650)])->save();
        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        $holds = Operation::query()->where('kind', 'conn.session_hold')->count();

        $this->travel(31)->days();

        expect(ConnHeldSessions::due(CarbonImmutable::now())->count())->toBe(0);
        app(ConnHeldSessionSweep::class)->run();
        expect(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe($holds);
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('still renews a dated session on an old server', function (): void {
        $this->travel(24)->days();

        expect(ConnHeldSessions::due(CarbonImmutable::now())->pluck('id')->all())->toBe([$this->held->id, $this->kept->id]);
    });

    it('extends the admin and held sessions in place at a wake on a 0.5.0 server, and never a peer-link session', function (): void {
        $seen = connServer('0.5.0');

        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect(extends_($seen))->toBe([null, null, null])
            ->and(collect($seen)->pluck('path')->contains('/api/auth/clients'))->toBeFalse()
            ->and($this->environment->fresh()->admin_session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue()
            ->and($this->held->fresh()->session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue()
            ->and($this->kept->fresh()->session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue();

        // Day 31: nothing is due, the same session still answers, and nobody pairs again.
        $this->travel(31)->days();
        expect(ConnHeldSessions::due(CarbonImmutable::now())->count())->toBe(0);
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('keeps a T3-carried session dated and renewed when extend answers 409 operation_forbidden', function (): void {
        $seen = connServer('0.5.0', 409, 'operation_forbidden');

        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect(extends_($seen))->toBe([null, null, null])
            ->and($this->environment->fresh()->admin_session_expires_at->getTimestamp())->toBe(now()->addDays(20)->getTimestamp())
            ->and($this->held->fresh()->session_expires_at->getTimestamp())->toBe(now()->addDays(30)->getTimestamp());
        $this->travel(24)->days();
        expect(ConnHeldSessions::due(CarbonImmutable::now())->count())->toBe(2);
    });

    it('records a session a 0.5.0 server no longer has as ended, renews none of it, and holds a new one at the next read', function (): void {
        connServer('0.5.0', 404, 'not_found');

        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect($this->held->fresh())->session->toBeNull()->revoked_at->not->toBeNull()->withdrawn_at->toBeNull()
            ->and($this->environment->fresh()->admin_session_expires_at->isFuture())->toBeFalse()
            ->and(ConnHeldSessions::due(CarbonImmutable::now()->addDays(24))->count())->toBe(0);
        // The Gateway session ended, so the sweep's renewal issues a new one first; then the Node's read holds again.
        $this->environment->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        readHeld($this->phone, $this->environment)->assertStatus(202);
        expect(revokes())->toBe([]);
    });

    it('reports a 400 invalid_session_ttl as an error and keeps the session dated, never as an old server', function (): void {
        Log::spy();
        connServer('0.5.0', 400, 'invalid_session_ttl');

        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect($this->held->fresh())->session->not->toBeNull()->revoked_at->toBeNull()
            ->and($this->held->fresh()->session_expires_at->getTimestamp())->toBe(now()->addDays(30)->getTimestamp());
        Log::shouldHaveReceived('log')->withArgs(fn (string $level, string $message, array $context): bool => $level === 'error'
            && $message === 'conn.session_extend_refused' && $context['status'] === 400)->atLeast()->once();
    });

    it('extends a host server\'s Gateway session in place at its registration on a 0.5.0 server', function (): void {
        $seen = connServer('0.5.0');
        app()->instance(T3ServerClient::class, hostT3Client());

        $environment = app(RegisterConnEnvironmentAction::class)->execute($this->host,
            new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', 'private-admin-host'));

        expect(collect($seen)->firstWhere('path', '/api/auth/clients/extend')['bearer'])->toBe('Bearer private-admin-host')
            ->and($environment->fresh()->admin_session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue();
    });

    it('calls no extend on a server older than 0.5.0', function (): void {
        $seen = connServer('0.4.2');

        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));

        expect(extends_($seen))->toBe([])->and($this->held->fresh()->session_expires_at->getTimestamp())->toBe(now()->addDays(30)->getTimestamp());
    });

    it('still denies a revoked long-lived session and keeps the other Node\'s', function (): void {
        connServer('0.5.0');
        app(ConnInstanceLifecycle::class)->projectWake(Instance::query()->findOrFail($this->environment->instance_id));
        $this->travel(31)->days();

        app(RemoveNodeAccessAction::class)->execute($this->phone, $this->host, $this->phone);
        endRevoke(revokes()[0]);

        expect(revokes()[0]->input['pairing_ids'])->toBe([$this->held->id])->and($this->held->fresh()->revoked_at)->not->toBeNull();
        readHeld($this->phone, $this->environment)->assertStatus(403);
        readHeld($this->laptop, $this->environment)->assertOk()->assertJsonPath('data.access_token', 'held-session-sentinel');
    });

    it('owes an unregistered host server\'s Gateway session until the server can revoke it', function (): void {
        $hostServer = ConnEnvironment::query()->create(['environment_id' => 'env-host', 'label' => 'host', 'url' => 'http://10.44.1.1:3773',
            'node_id' => $this->host->id, 'admin_session' => 'private-admin-host', 'admin_session_expires_at' => now()->addDays(3650), 'registered_at' => now()]);
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, $hostServer->environment_id);

        $seen = connServer('0.4.2');
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(ConnOwedGatewayRevoke::query()->count())->toBe(1)
            ->and(collect($seen)->pluck('path')->contains(ConnSessionLifetime::SelfRevokeRoute))->toBeFalse();

        // The server is upgraded to 0.5.0.
        Http::swap(new HttpFactory);
        $seen = connServer('0.5.0');
        $this->artisan('conn:owed-work:advance')->assertSuccessful();
        expect(ConnOwedGatewayRevoke::query()->count())->toBe(0)
            ->and(collect($seen)->firstWhere('path', '/api/auth/logout'))->toMatchArray(['bearer' => 'Bearer private-admin-host', 'raw' => '']);
    });

    it('treats a 401 on logout as done, so a retry after an unrecorded success settles the owed revoke', function (): void {
        ConnOwedGatewayRevoke::query()->create(['environment_id' => 'env-host', 'url' => 'http://10.44.1.1:3773', 'admin_session' => 'private-admin-host',
            'admin_session_expires_at' => now()->addDays(3650)]);
        connServer('0.5.0', logout: 401);

        $this->artisan('conn:owed-work:advance')->assertSuccessful();

        expect(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });
});

it('projects an admitted Rust :dataset through the stock held-session writer', function (bool $renew): void {
    config(['orbit.rust_conn_operations_socket' => '/fixture/conn.sock']);
    $caller = $this->phone;
    $environment = $this->environment;
    if (! $caller instanceof Node || ! $environment instanceof ConnEnvironment) {
        throw new RuntimeException('Expected a caller and a registered environment.');
    }

    $admission = app(AdmitConnSessionHoldAction::class);
    $previous = $renew
        ? ConnPairing::query()->create(['node_id' => $caller->id, 'conn_environment_id' => $environment->id,
            'held' => true, 'client_label' => 'previous hold', 'session' => 'fixture-previous-session', 'session_expires_at' => now()->addDays(3650)])
        : null;
    $operation = $previous === null
        ? $admission->hold($caller, $environment)
        : $admission->renew($previous, forProvenanceUpgrade: true);
    if (! $operation instanceof Operation) {
        throw new RuntimeException('Expected an admitted Rust hold.');
    }

    $label = ConnPairing::query()->findOrFail($operation->target_id)->client_label;
    $owner = ['operation_id' => $operation->id, 'environment_id' => $environment->id,
        'pairing_id' => $operation->target_id, 'caller_node_id' => $caller->id];
    $receipt = Arr::except(heldReceipt($operation), ['session_ref', 'link_ref']);
    $receipt['private_result'] = Crypt::encryptString(json_encode([
        'owner' => $owner, 'purpose' => 'held_session', 'registered_url' => $environment->url,
        'link_id' => $receipt['pairing_link_id'], 'link_expires_at' => $receipt['link_expires_at'], 'credential' => 'fixture-held-session',
    ], JSON_THROW_ON_ERROR));
    Http::preventStrayRequests();
    Http::fake([
        '*/terminal-attempt' => Http::sequence()->pushStatus(409)->push([
            'operation_id' => $operation->id, 'run_id' => $operation->state['swamp_run_id'], 'status' => 'succeeded',
            'started_at' => now()->toISOString(), 'private_receipt' => $receipt,
        ]),
        '*/session-hold/link' => function (Request $request) use ($owner, $label) {
            expect($request['owner'])->toBe($owner)
                ->and($request['server']['admin_session'])->toBe('private-admin-fix-login')
                ->and($request['label'])->toBe($label)
                ->and($request['scopes'])->toBe(IssueConnPairingAction::Scopes)
                ->and($request['session_ttl'])->toBe(ConnSessionLifetime::UntilRevoked)
                ->and($request['orbit_held'])->toBeTrue();

            return Http::response(['private_result' => 'encrypted-fixture-link']);
        },
        '*/session-hold/redeem' => function (Request $request) {
            expect($request['private_link'])->toBe('encrypted-fixture-link');

            return Http::response([]);
        },
        '*/retire-attempts' => Http::response(status: 204),
    ]);

    app(RustConnOperations::class)->run($operation->id);

    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and(ConnPairing::query()->findOrFail($operation->target_id)->session)->toBe('fixture-held-session')
        ->and($operation->result)->not->toHaveKey('private_result')
        ->and($this->vault->sent)->toBe([]);
    if ($previous !== null) {
        expect($previous->refresh()->withdrawn_at)->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$previous->id]);
    }
    Http::assertSentCount(5);
})->with(['hold' => false, 'provenance renewal' => true]);

/** The calls an owed revoke made after the gate, each with the session it named. */
function owedCalls(ArrayObject $seen): array
{
    return collect($seen->getArrayCopy())->reject(fn (array $call): bool => $call['path'] === '/health')
        ->map(fn (array $call): string => trim($call['path'].' '.($call['body']['sessionId'] ?? '')))->values()->all();
}

/** Ends a revoke with the session receipt Swamp shaped and the run's failure detail. */
function endRevokeReceipt(Operation $operation, array $receipt, string $detail): Operation
{
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => HeldRun]])->save();

    return app(ConnRevocationProjection::class)->apply($operation->fresh(), ['run_id' => HeldRun, 'status' => 'failed',
        'started_at' => now()->subSeconds(2)->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['session_receipt' => json_encode($receipt, JSON_THROW_ON_ERROR), 'link_receipt' => '{"valid":true,"completed":[],"revoked":0}'],
        'failure' => ['detail' => $detail]]);
}

/** A 0.5.0 server on which the Node's grant goes while it extends the held session; then it answers that extend with $answer. */
function racedServer(ConnPairing $held, int|string $answer): void
{
    Http::fake(function (Request $request) use ($held, $answer) {
        if (parse_url($request->url(), PHP_URL_PATH) === '/health') {
            return Http::response(['server' => 'conn-server', 'version' => '0.5.0']);
        }
        if (($request->header('Authorization')[0] ?? null) === 'Bearer held-session-sentinel') {
            DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($held));
            if ($answer === 'timeout') {
                throw new ConnectionException('cURL error 28: Operation timed out');
            }
            if ($answer !== 200) {
                return Http::response(['code' => 'internal'], $answer);
            }
        }

        return Http::response(['sessionId' => 'own', 'expiresAt' => now()->addDays(3650)->toJSON()]);
    });
}

describe('an unregistered host server\'s held sessions, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        $this->laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $this->laptop->id, 'serving_node_id' => $this->host->id]);
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->laptop, $this->hostServer));
        $this->active = ConnPairing::query()->where('node_id', $this->phone->id)->sole();
        $this->withdrawn = ConnPairing::query()->where('node_id', $this->laptop->id)->sole();
        // The laptop's session was withdrawn; its revoke failed and waits for its retry.
        DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($this->withdrawn));
        endRevoke(revokes()[0], 'failed', 'conn.revocation_failed');
        // A settled held session owes nothing.
        ConnPairing::query()->create(['node_id' => $this->phone->id, 'conn_environment_id' => $this->hostServer->id, 'client_label' => 'phone via Orbit settled0',
            'held' => true, 'revoked_at' => now()]);
        $this->inventory = [
            ['sessionId' => 'gateway', 'subject' => 'one-time-token', 'current' => true, 'client' => ['label' => 'Orbit Gateway']],
            ['sessionId' => 'active', 'subject' => 'one-time-token', 'current' => false, 'client' => ['label' => $this->active->client_label]],
            ['sessionId' => 'withdrawn', 'subject' => 'one-time-token', 'current' => false, 'client' => ['label' => $this->withdrawn->client_label]],
            ['sessionId' => 'device', 'subject' => 'one-time-token', 'current' => false, 'client' => ['label' => 'phone via Orbit device00']],
            ['sessionId' => 'oauth', 'subject' => 'mcp-client', 'current' => false, 'client' => ['label' => $this->active->client_label]],
        ];
    });

    it('owes the active and the withdrawn held session with the Gateway session, and revokes both before it logs that session out', function (): void {
        expect($this->withdrawn->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();

        expect(app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host'))->toBeTrue()
            ->and(ConnPairing::query()->where('held', true)->exists())->toBeFalse()
            ->and(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toBe([$this->active->client_label, $this->withdrawn->client_label]);

        $seen = connServer('0.5.0', clients: $this->inventory);
        app(ConnOwedWork::class)->reconcile();

        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke active', '/api/auth/clients/revoke withdrawn', '/api/auth/logout'])
            ->and(collect($seen->getArrayCopy())->where('path', '!=', '/health')->pluck('bearer')->unique()->values()->all())->toBe(['Bearer private-admin-host'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('keeps the held sessions and the logout owed while a held revoke fails, and logs out only once both are revoked', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');

        $seen = connServer('0.5.0', clients: $this->inventory, revoke: 500);
        app(ConnOwedWork::class)->reconcile();
        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke active'])
            ->and(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toHaveCount(2);

        Http::swap(new HttpFactory);
        $seen = connServer('0.5.0', clients: $this->inventory);
        app(ConnOwedWork::class)->reconcile();
        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke active', '/api/auth/clients/revoke withdrawn', '/api/auth/logout'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('still revokes the held sessions after the server registered again with the kept bearer, and never logs that bearer out', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $seen = connServer('0.5.0', clients: $this->inventory);
        app()->instance(T3ServerClient::class, hostT3Client());

        app(RegisterConnEnvironmentAction::class)->execute($this->host,
            new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', 'private-admin-host'));
        expect(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toHaveCount(2);
        app(ConnOwedWork::class)->reconcile();

        expect(collect(owedCalls($seen))->filter(fn (string $call): bool => str_starts_with($call, '/api/auth/clients/revoke') || $call === '/api/auth/logout')->values()->all())
            ->toBe(['/api/auth/clients/revoke active', '/api/auth/clients/revoke withdrawn'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });
});

describe('hardening of held sessions on registered servers', function (): void {
    it('keeps a held pairing withdrawn and owed when its matched revoke failed, and settles it only on a clean zero-match lookup', function (string $detail): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $unknown = endHold(holdOperation($this->phone, $this->environment), 'failed', 'conn.pairing_outcome_unknown');
        $pairing = ConnPairing::query()->findOrFail($unknown->target_id);

        // Swamp found the session, and its revoke timed out: the receipt counts no revocation and claims no unmatched lookup.
        $failed = endRevokeReceipt(revokes()[0], ['valid' => false, 'completed' => [], 'revoked' => 0], $detail);
        expect($failed->error_code)->toBe('conn.revocation_failed')
            ->and($pairing->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();

        $this->travel(ConnOwedWork::RetryMinutes + 1)->minutes();
        app(ConnOwedWork::class)->reconcile();
        expect(revokes())->toHaveCount(2)->and(revokes()[1]->input['pairing_ids'])->toBe([$pairing->id]);

        // The inventory lookup found nothing to revoke: the selection fails unmatched before any request, and that settles it.
        expect(endRevokeReceipt(revokes()[1], [], 'conn.revocation_unmatched')->error_code)->toBe('conn.revocation_unmatched')
            ->and($pairing->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    })->with(['conn.revocation_failed', 'conn.revocation_unmatched']);

    it('refuses to move a host server to another URL while a hold is open, and never sends the admin session to a URL a hold was not admitted for', function (): void {
        $hostServer = heldHostServer($this->host);
        $hold = app(AdmitConnSessionHoldAction::class)->hold($this->phone, $hostServer);
        app()->instance(T3ServerClient::class, hostT3Client());
        connServer('0.4.2');

        expect(fn () => app(RegisterConnEnvironmentAction::class)->execute($this->host,
            new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.2:3773', 'private-admin-moved')))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('operation.target_busy'));
        expect($hostServer->fresh())->url->toBe('http://10.44.1.1:3773')->admin_session->toBe('private-admin-host');

        // A move the registration did not refuse: the start fails closed before it copies the admin session anywhere.
        $hostServer->forceFill(['url' => 'http://10.44.1.2:3773', 'admin_session' => 'private-admin-moved'])->save();
        $sent = count($this->vault->sent);
        expect(fn () => app(ConnSessionHoldProjection::class)->workflowInput($hold->fresh()))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.environment_changed')->and($error->status)->toBe(409));
        expect(count($this->vault->sent))->toBe($sent);
        // The refused start reached no server, so its pairing owes nothing.
        app(ConnSessionHoldProjection::class)->refused($hold->fresh());
        expect(ConnPairing::query()->findOrFail($hold->target_id))->revoked_at->not->toBeNull()->withdrawn_at->toBeNull()->session->toBeNull();

        // At the URL it was admitted for, the start copies the admin session.
        $hostServer->forceFill(['url' => 'http://10.44.1.1:3773'])->save();
        app(ConnSessionHoldProjection::class)->workflowInput($hold->fresh());
        expect(count($this->vault->sent))->toBeGreaterThan($sent);
    });

    it('cleans up for the Gateway Node a host server whose registering Node was removed', function (): void {
        ConnCleanupWorkerFixture::fake();
        $registrar = heldNode('registrar', '10.44.0.80');
        $hostServer = heldHostServer($registrar, 'orphan');
        $hostServer->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        app(NodeRemovalRecords::class)->remove(['node_id' => $registrar->id, 'name' => 'registrar', 'task_vm_id' => null, 'route_ids' => []], [], ['routes' => []]);
        expect($hostServer->fresh()->node_id)->toBeNull();

        expect(app(ConnOwedWork::class)->reconcile())->toContain($hostServer->id)
            ->and(cleanups())->toHaveCount(1)
            ->and(cleanups()[0]->input)->toMatchArray(['conn_environment_id' => $hostServer->id, 'caller_node_id' => SwampNodeFixture::Id, 'cleanup_version' => 2]);
        // The next tick finds the cleanup it admitted and starts no other.
        app(ConnOwedWork::class)->reconcile();
        expect(cleanups())->toHaveCount(1);
    });

    it('skips a held session whose server was unregistered during the sweep, and still renews the servers after it', function (): void {
        $servers = collect(['first', 'gone', 'last'])->map(fn (string $name): ConnEnvironment => heldHostServer($this->host, $name))->all();
        foreach ($servers as $server) {
            endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $server));
        }
        $this->travel(24)->days();
        foreach ($servers as $index => $server) {
            $server->forceFill(['admin_session_expires_at' => now()->addDays(20)])->save();
            ConnPairing::query()->where('conn_environment_id', $server->id)->update(['session_expires_at' => now()->addDays($index + 1)]);
        }
        // The operator unregisters the second server while the sweep admits the first renewal, after it read the due sessions.
        $unregistered = false;
        Operation::created(function (Operation $operation) use (&$unregistered, $servers): void {
            if (! $unregistered && $operation->kind === 'conn.session_hold') {
                $unregistered = true;
                app(UnregisterConnEnvironmentAction::class)->execute($this->phone, $servers[1]->environment_id);
            }
        });

        $admitted = app(ConnHeldSessionSweep::class)->run();

        expect(Operation::query()->whereIn('id', $admitted)->orderBy('id')->get()->map(fn (Operation $operation): int => $operation->input['conn_environment_id'])->all())
            ->toBe([$servers[0]->id, $servers[2]->id])
            ->and(ConnEnvironment::query()->find($servers[1]->id))->toBeNull()
            ->and(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toHaveCount(1);
    });
});

describe('an extension that a withdrawal races, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $this->held = ConnPairing::query()->where('held', true)->sole();
    });

    it('keeps the end a confirmed extension moved for a session withdrawn meanwhile, and never settles it at the old end', function (): void {
        racedServer($this->held, 200);

        app(ConnSessionLifetime::class)->migrate($this->environment);

        $held = $this->held->fresh();
        expect($held)->withdrawn_at->not->toBeNull()->revoked_at->toBeNull()->extending_at->toBeNull()
            ->and($held->session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue();
        $this->travel(31)->days();
        app(ConnHeldSessions::class)->settleEnded(CarbonImmutable::now());
        expect($this->held->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();
        endRevoke(revokes()[0]);
        expect($this->held->fresh())->withdrawn_at->toBeNull()->revoked_at->not->toBeNull();
    });

    it('owes the revoke of a session withdrawn during an extension of unknown outcome until a revoke covers it', function (int|string $answer): void {
        racedServer($this->held, $answer);

        app(ConnSessionLifetime::class)->migrate($this->environment);

        expect($this->held->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull()->session_expires_at->toBeNull()->extending_at->toBeNull();
        $this->travel(31)->days();
        app(ConnHeldSessions::class)->settleEnded(CarbonImmutable::now());
        expect($this->held->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();
        endRevoke(revokes()[0]);
        expect($this->held->fresh())->revoked_at->not->toBeNull();
    })->with([500, 'timeout']);

    it('keeps serving a session whose extension outcome is unknown, and never settles it by its old end once withdrawn', function (): void {
        connServer('0.5.0', 503);

        app(ConnSessionLifetime::class)->migrate($this->environment);

        expect($this->held->fresh())->extending_at->not->toBeNull()
            ->and($this->held->fresh()->session_expires_at->getTimestamp())->toBe(now()->addDays(30)->getTimestamp());
        readHeld($this->phone, $this->environment)->assertOk()->assertJsonPath('data.pairing_id', $this->held->id);
        DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($this->held));
        $this->travel(31)->days();
        app(ConnHeldSessions::class)->settleEnded(CarbonImmutable::now());
        expect($this->held->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull()
            ->and(collect(revokes())->map(fn (Operation $revoke): array => $revoke->input['pairing_ids'])->all())->toBe([[$this->held->id]]);
    });

    it('clears the mark once the server answers the extension with a refusal', function (): void {
        connServer('0.5.0', 409, 'operation_forbidden');

        app(ConnSessionLifetime::class)->migrate($this->environment);

        expect($this->held->fresh())->extending_at->toBeNull()->withdrawn_at->toBeNull()
            ->and($this->held->fresh()->session_expires_at->getTimestamp())->toBe(now()->addDays(30)->getTimestamp());
    });
});

/**
 * A 0.5.0 server that answers each call through `$answer`, which sees the path, the bearer and the request; returns the calls it saw
 * after the gate.
 *
 * @param  Closure(string, ?string, Request): mixed  $answer
 */
function scriptedServer(Closure $answer): ArrayObject
{
    $seen = new ArrayObject;
    Http::fake(function (Request $request) use ($seen, $answer) {
        $path = (string) parse_url($request->url(), PHP_URL_PATH);
        if ($path === '/health') {
            return Http::response(['server' => 'conn-server', 'version' => '0.5.0']);
        }
        $bearer = $request->header('Authorization')[0] ?? null;
        $seen[] = ['path' => $path, 'body' => $request->data(), 'bearer' => $bearer];

        return $answer($path, $bearer, $request) ?? Http::response([], 404);
    });

    return $seen;
}

describe('owed revokes of an unregistered host server, after review', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $this->active = ConnPairing::query()->where('held', true)->sole();
        $this->row = fn (string $id, string $label): array => ['sessionId' => $id, 'subject' => 'one-time-token', 'current' => false, 'client' => ['label' => $label]];
        app()->instance(T3ServerClient::class, hostT3Client());
        $this->register = fn (string $bearer, string $url = 'http://10.44.1.1:3773'): ConnEnvironment => app(RegisterConnEnvironmentAction::class)
            ->execute($this->host, new RegisterConnEnvironmentData('env-host', 'host', $url, $bearer));
    });

    it('owes one row for a bearer that two unregisters of the same server kept, and logs it out only after every held revoke', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        connServer('0.4.2');
        // The server registers again with the kept bearer, holds a newer session, and is unregistered again before any reconcile.
        $again = ($this->register)('private-admin-host');
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $again));
        $newer = ConnPairing::query()->where('conn_environment_id', $again->id)->where('held', true)->sole();
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        expect(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toBe([$this->active->client_label, $newer->client_label]);

        Http::swap(new HttpFactory);
        $seen = connServer('0.5.0', clients: [($this->row)('older', $this->active->client_label), ($this->row)('newer', $newer->client_label)]);
        app(ConnOwedWork::class)->reconcile();

        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke older', '/api/auth/clients/revoke newer', '/api/auth/logout'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('logs a bearer out once, from the last of two owed rows that share it, after both rows\' held revokes', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        ConnOwedGatewayRevoke::query()->create(['environment_id' => 'env-host', 'url' => 'http://10.44.1.1:3773', 'admin_session' => 'private-admin-host',
            'admin_session_expires_at' => now()->addDays(3650), 'held_labels' => ['phone via Orbit second00']]);

        $seen = connServer('0.5.0', clients: [($this->row)('first', $this->active->client_label), ($this->row)('second', 'phone via Orbit second00')]);
        app(ConnOwedWork::class)->reconcile();

        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke first', '/api/auth/clients', '/api/auth/clients/revoke second', '/api/auth/logout'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('sends no logout when the server registers again with the kept bearer while the held revokes run', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $registered = false;
        $seen = scriptedServer(function (string $path) use (&$registered) {
            if ($path === '/api/auth/clients/revoke' && ! $registered) {
                $registered = true;
                ($this->register)('private-admin-host');
            }

            return match ($path) {
                '/api/auth/clients' => Http::response([($this->row)('active', $this->active->client_label)]),
                '/api/auth/clients/revoke' => Http::response(['revoked' => true]),
                '/api/auth/clients/extend' => Http::response(['code' => 'forbidden', 'reason' => 'forbidden'], 409),
                default => null,
            };
        });

        app(ConnOwedWork::class)->reconcile();

        expect($registered)->toBeTrue()
            ->and(collect(owedCalls($seen))->contains('/api/auth/logout'))->toBeFalse()
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0)
            ->and(ConnEnvironment::query()->where('environment_id', 'env-host')->sole()->admin_session)->toBe('private-admin-host');
    });

    it('refuses a registration with the kept bearer once its logout was claimed, and keeps the claim while the logout fails', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $refused = null;
        scriptedServer(function (string $path) use (&$refused) {
            if ($path === ConnSessionLifetime::SelfRevokeRoute) {
                try {
                    ($this->register)('private-admin-host');
                } catch (ResourceOperationException $error) {
                    $refused = $error;
                }

                return Http::response(['code' => 'internal'], 500);
            }

            return match ($path) {
                '/api/auth/clients' => Http::response([($this->row)('active', $this->active->client_label)]),
                '/api/auth/clients/revoke' => Http::response(['revoked' => true]),
                default => null,
            };
        });

        app(ConnOwedWork::class)->reconcile();

        expect($refused?->errorCode)->toBe('conn.session_revoking')->and($refused?->status)->toBe(409)
            ->and(ConnEnvironment::query()->where('environment_id', 'env-host')->exists())->toBeFalse()
            ->and(ConnOwedGatewayRevoke::query()->sole())->logout_started_at->not->toBeNull()->held_labels->toBeNull();
        expect(fn () => ($this->register)('private-admin-host'))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.session_revoking'));
    });

    it('revokes the held sessions with the replacement admin session after the registration cleanup ended the kept one', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        connServer('0.4.2');
        ($this->register)('private-admin-replacement');
        // The registration's cleanup revoked the earlier Gateway session: the server refuses the kept bearer now.
        Http::swap(new HttpFactory);
        $seen = scriptedServer(fn (string $path, ?string $bearer) => $bearer === 'Bearer private-admin-host'
            ? Http::response(['code' => 'unauthorized'], 401)
            : match ($path) {
                '/api/auth/clients' => Http::response([($this->row)('active', $this->active->client_label)]),
                '/api/auth/clients/revoke' => Http::response(['revoked' => true]),
                default => null,
            });

        app(ConnOwedWork::class)->reconcile();

        expect(collect($seen->getArrayCopy())->map(fn (array $call): string => $call['path'].' '.($call['body']['sessionId'] ?? '').' '.$call['bearer'])->filter(fn (string $call): bool => ! str_contains($call, 'gateway_sessions'))->values()->all())
            ->toBe(['/api/auth/clients  Bearer private-admin-replacement', '/api/auth/clients/revoke active Bearer private-admin-replacement', '/api/auth/logout  Bearer private-admin-host'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('keeps the labels owed and sends no logout when the client list is malformed', function (string $body): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $seen = scriptedServer(fn (string $path) => match ($path) {
            '/api/auth/clients' => Http::response($body, 200, ['Content-Type' => 'application/json']),
            '/api/auth/clients/revoke', ConnSessionLifetime::SelfRevokeRoute => Http::response(['revoked' => true]),
            default => null,
        });

        app(ConnOwedWork::class)->reconcile();

        expect(owedCalls($seen))->toBe(['/api/auth/clients'])
            ->and(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toBe([$this->active->client_label]);
    })->with([
        'an object' => ['{}'],
        'an object of rows' => ['{"0":{"sessionId":"active","subject":"one-time-token"}}'],
        'a row that is no object' => ['[5]'],
        'an empty session id' => ['[{"sessionId":"","subject":"one-time-token"}]'],
        'a subject that is no string' => ['[{"sessionId":"active","subject":7,"client":{"label":"x"}}]'],
        'a label that is no string' => ['[{"sessionId":"active","subject":"one-time-token","client":{"label":5}}]'],
        'a client that is no object' => ['[{"sessionId":"active","subject":"one-time-token","client":"x"}]'],
        'a current that is no boolean' => ['[{"sessionId":"active","subject":"one-time-token","current":"no","client":{"label":"x"}}]'],
        'a row without subject' => ['[{"sessionId":"active","current":false,"client":{"label":"phone via Orbit x"}}]'],
        'a row without client' => ['[{"sessionId":"active","subject":"one-time-token","current":false}]'],
        'a row without current' => ['[{"sessionId":"active","subject":"one-time-token","client":{"label":"phone via Orbit x"}}]'],
        'one good and one malformed row' => ['[{"sessionId":"good","subject":"one-time-token","client":{"label":"x"}},{"sessionId":7}]'],
        'no JSON' => ['<html>'],
    ]);

    it('owes at unregister a held session that a revoke settled before its hold ended, and revokes it after a failed retry', function (): void {
        $laptop = heldNode('laptop', '10.44.0.78');
        NodeAccess::query()->create(['consumer_node_id' => $laptop->id, 'serving_node_id' => $this->host->id]);
        $hold = app(AdmitConnSessionHoldAction::class)->hold($laptop, $this->hostServer);
        // A revoke settled the pairing while its hold ran; the hold's end withdraws the session it made and owes its revoke.
        ConnPairing::query()->whereKey($hold->target_id)->update(['revoked_at' => now()]);
        endHold($hold);
        $raced = ConnPairing::query()->findOrFail($hold->target_id);
        expect($raced)->withdrawn_at->not->toBeNull()->revoked_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$raced->id]);
        endRevoke(revokes()[0], 'failed', 'conn.revocation_failed');

        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        expect(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toBe([$this->active->client_label, $raced->client_label]);

        $seen = connServer('0.5.0', clients: [($this->row)('active', $this->active->client_label), ($this->row)('raced', $raced->client_label)]);
        app(ConnOwedWork::class)->reconcile();
        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke active', '/api/auth/clients/revoke raced', '/api/auth/logout']);
    });
});

describe('held sessions that their server lost during the sweep or admission', function (): void {
    beforeEach(function (): void {
        $this->servers = collect(['first', 'second'])->map(fn (string $name): ConnEnvironment => heldHostServer($this->host, $name))->all();
        foreach ($this->servers as $server) {
            endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $server));
        }
        $this->pairings = collect($this->servers)->map(fn (ConnEnvironment $server): ConnPairing => ConnPairing::query()->where('conn_environment_id', $server->id)->sole())->all();
    });

    it('skips in the grant check a server unregistered after the sweep read its sessions, and still withdraws the next lost grant', function (): void {
        // The phone lost its grant to the host another way; the first server is unregistered as the sweep reads the sessions.
        NodeAccess::query()->where('consumer_node_id', $this->phone->id)->delete();
        NodeAccess::query()->create(['consumer_node_id' => $this->phone->id, 'serving_node_id' => $this->phone->id]);
        $unregistered = false;
        ConnPairing::retrieved(function () use (&$unregistered): void {
            if (! $unregistered) {
                $unregistered = true;
                ConnEnvironment::withoutEvents(fn () => app(ConnEnvironmentRemoval::class)->remove([$this->servers[0]]));
            }
        });

        app(ConnHeldSessionSweep::class)->run();

        expect($unregistered)->toBeTrue()
            ->and(ConnEnvironment::query()->find($this->servers[0]->id))->toBeNull()
            ->and($this->pairings[1]->fresh())->withdrawn_at->not->toBeNull();
    });

    it('revokes nothing, and throws nothing, for a pairing whose server or row went before its owed revoke', function (): void {
        $gone = $this->pairings[0];
        app(ConnEnvironmentRemoval::class)->remove([$this->servers[0]]);
        expect(app(ConnHeldSessions::class)->revoke($gone))->toBeNull();

        $removed = $this->pairings[1];
        ConnPairing::query()->whereKey($removed->id)->delete();
        expect(app(ConnHeldSessions::class)->revoke($removed))->toBeNull()
            ->and(revokes())->toBe([]);
    });

    it('admits no renewal of a pairing withdrawn, not due, ungranted or removed by the time admission holds the server lock', function (): void {
        $admit = app(AdmitConnSessionHoldAction::class);
        [$first, $second] = $this->pairings;
        // Not due yet: 30 days remain.
        expect($admit->renew($first))->toBeNull();

        ConnPairing::query()->whereIn('id', [$first->id, $second->id])->update(['session_expires_at' => now()->addDays(3)]);
        // Withdrawn after the caller read it, before the admission took the lock.
        DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($first));
        $holds = Operation::query()->where('kind', 'conn.session_hold')->count();
        expect($admit->renew($first))->toBeNull();

        // The Node lost its grant.
        NodeAccess::query()->where('consumer_node_id', $this->phone->id)->delete();
        expect($admit->renew($second))->toBeNull();

        // Its server was unregistered.
        NodeAccess::query()->create(['consumer_node_id' => $this->phone->id, 'serving_node_id' => $this->host->id]);
        app(ConnEnvironmentRemoval::class)->remove([$this->servers[1]]);
        expect($admit->renew($second))->toBeNull()
            ->and(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe($holds);
    });
});

describe('a refused hold start', function (): void {
    it('deletes the admin session copy the start made before it was refused', function (): void {
        $hold = app(AdmitConnSessionHoldAction::class)->hold($this->phone, heldHostServer($this->host));
        app(ConnSessionHoldProjection::class)->workflowInput($hold->fresh());
        $key = $hold->input['execution_secrets']['admin_session']['key'];
        expect(collect($this->vault->sent)->where('type', 'vault.put')->pluck('payload.key')->all())->toContain($key);

        DB::transaction(fn () => app(ConnSessionHoldProjection::class)->refused($hold->fresh()));

        expect(collect($this->vault->sent)->where('type', 'vault.delete')->pluck('payload.key')->all())->toBe([$key])
            ->and(ConnPairing::query()->findOrFail($hold->target_id))->revoked_at->not->toBeNull();
    });
});

describe('extension attempts that overlap or lose their answer, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $this->held = ConnPairing::query()->where('held', true)->sole();
    });

    it('keeps the uncertainty an earlier attempt left when a later one is refused, so a withdrawal is never settled at the old end', function (): void {
        connServer('0.5.0', 503);
        app(ConnSessionLifetime::class)->migrate($this->environment);
        expect($this->held->fresh()->extending_at)->not->toBeNull();

        Http::swap(new HttpFactory);
        connServer('0.5.0', 429, 'rate_limited');
        app(ConnSessionLifetime::class)->migrate($this->environment);
        expect($this->held->fresh())->extending_at->not->toBeNull()->extend_claim->toBeNull();

        DB::transaction(fn () => app(ConnHeldSessions::class)->withdraw($this->held));
        $this->travel(31)->days();
        app(ConnHeldSessions::class)->settleEnded(CarbonImmutable::now());
        expect($this->held->fresh())->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();
    });

    it('records a confirmed end but leaves the mark to a newer attempt that took the claim meanwhile', function (): void {
        Http::fake(function (Request $request) {
            if (parse_url($request->url(), PHP_URL_PATH) === '/health') {
                return Http::response(['server' => 'conn-server', 'version' => '0.5.0']);
            }
            if (($request->header('Authorization')[0] ?? null) === 'Bearer held-session-sentinel') {
                ConnPairing::query()->whereKey($this->held->id)->update(['extend_claim' => (string) Str::uuid()]);
            }

            return Http::response(['sessionId' => 'own', 'expiresAt' => now()->addDays(3650)->toJSON()]);
        });

        app(ConnSessionLifetime::class)->migrate($this->environment);

        expect($this->held->fresh())->extending_at->not->toBeNull()
            ->and($this->held->fresh()->session_expires_at->gt(ConnSessionLifetime::longLived()))->toBeTrue();
    });
});

/** The T3 server at env-host, as registration reads it, which runs `$during` while it checks the admin session. */
function hostT3ClientDuring(Closure $during, bool $rejects = false): T3ServerClient
{
    return new class($during, $rejects) implements T3ServerClient
    {
        public function __construct(private Closure $during, private bool $rejects) {}

        public function describe(string $baseUrl): T3EnvironmentDescriptor
        {
            return new T3EnvironmentDescriptor('env-host', 'host', '0.0.20');
        }

        public function describes(array $baseUrls, float $timeoutSeconds): array
        {
            return [];
        }

        public function session(string $baseUrl, string $adminSession): T3AdminSession
        {
            ($this->during)();
            if ($this->rejects) {
                throw T3ServerException::rejected($baseUrl, 'session');
            }

            return new T3AdminSession($adminSession, CarbonImmutable::now()->addDays(30), ['access:read', 'access:write']);
        }

        public function shell(string $baseUrl, string $adminSession): array
        {
            return [];
        }

        public function shells(array $servers, float $timeoutSeconds): array
        {
            return [];
        }
    };
}

describe('owed revokes and registration races, after the second review', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $this->active = ConnPairing::query()->where('held', true)->sole();
        $this->row = fn (string $id, string $label, string $subject = 'one-time-token'): array => ['sessionId' => $id, 'subject' => $subject, 'current' => false, 'client' => ['label' => $label]];
        app()->instance(T3ServerClient::class, hostT3Client());
        $this->register = fn (string $bearer): ConnEnvironment => app(RegisterConnEnvironmentAction::class)
            ->execute($this->host, new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', $bearer));
    });

    it('revokes an owed held session by its label whatever subject the server gave it', function (string $subject): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $seen = connServer('0.7.1', clients: [($this->row)('held', $this->active->client_label, $subject), ($this->row)('device', 'phone via Orbit device00')]);

        app(ConnOwedWork::class)->reconcile();

        expect(owedCalls($seen))->toBe(['/api/auth/clients', '/api/auth/clients/revoke held', '/api/auth/logout'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    })->with(['a token-exchange session' => ['one-time-token'], 'an Orbit-held session' => ['orbit-held-session']]);

    it('refuses a registration whose bearer was logged out and its owed row deleted while the registration checked it', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $owed = ConnOwedGatewayRevoke::query()->sole();
        // The reconcile revokes the held session and logs the bearer out while the registration validates that bearer.
        app()->instance(T3ServerClient::class, hostT3ClientDuring(function () use ($owed): void {
            connServer('0.5.0', clients: [($this->row)('held', $this->active->client_label)]);
            app(ConnSessionLifetime::class)->revokeOwed($owed);
            expect(ConnOwedGatewayRevoke::query()->count())->toBe(0);
        }));

        expect(fn () => ($this->register)('private-admin-host'))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.session_revoking')->and($error->status)->toBe(409));
        expect(ConnEnvironment::query()->where('environment_id', 'env-host')->exists())->toBeFalse();
    });

    it('keeps the held labels owed when a replacement registration commits before the kept bearer answers 401, then revokes them with it', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $replaced = false;
        scriptedServer(function (string $path, ?string $bearer) use (&$replaced) {
            if ($path === '/api/auth/clients/extend') {
                return Http::response(['code' => 'operation_forbidden', 'reason' => 'operation_forbidden'], 409);
            }
            if ($path === '/api/auth/clients' && $bearer === 'Bearer private-admin-host' && ! $replaced) {
                // The replacement registers, and its cleanup revokes the kept session before the server answers.
                $replaced = true;
                ($this->register)('private-admin-replacement');

                return Http::response(['code' => 'unauthorized'], 401);
            }

            return null;
        });

        app(ConnOwedWork::class)->reconcile();
        expect($replaced)->toBeTrue()
            ->and(ConnOwedGatewayRevoke::query()->sole()->held_labels)->toBe([$this->active->client_label]);

        Http::swap(new HttpFactory);
        $seen = scriptedServer(fn (string $path, ?string $bearer) => $bearer === 'Bearer private-admin-host'
            ? Http::response(['code' => 'unauthorized'], 401)
            : match ($path) {
                '/api/auth/clients' => Http::response([($this->row)('held', $this->active->client_label)]),
                '/api/auth/clients/revoke' => Http::response(['revoked' => true]),
                default => null,
            });
        app(ConnOwedWork::class)->reconcile();

        expect(collect($seen->getArrayCopy())->map(fn (array $call): string => trim($call['path'].' '.($call['body']['sessionId'] ?? '')).' '.$call['bearer'])->all())
            ->toBe(['/api/auth/clients Bearer private-admin-replacement', '/api/auth/clients/revoke held Bearer private-admin-replacement', '/api/auth/logout Bearer private-admin-host'])
            ->and(ConnOwedGatewayRevoke::query()->count())->toBe(0);
    });

    it('admits no cleanup, and throws nothing, for a server unregistered after the owed work read it', function (): void {
        ConnCleanupWorkerFixture::fake();
        $this->hostServer->forceFill(['cleanup_version' => 2, 'cleanup_completed_version' => 1])->save();
        $removed = false;
        ConnEnvironment::retrieved(function (ConnEnvironment $environment) use (&$removed): void {
            if (! $removed && $environment->id === $this->hostServer->id) {
                $removed = true;
                DB::table('conn_environments')->where('id', $environment->id)->delete();
            }
        });

        app(ConnOwedWork::class)->advance($this->hostServer->id);

        expect($removed)->toBeTrue()->and(cleanups())->toBe([]);
    });
});

describe('Orbit-held provenance on an upgraded Conn Server, with the hourly tick disabled', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        // Held before the server took orbitHeld: an until-revoked session with no provenance.
        $this->old = ConnPairing::query()->where('held', true)->sole();
        $this->old->forceFill(['session_expires_at' => now()->addDays(3650)])->save();
        $this->row = fn (string $label, string $subject): array => ['sessionId' => 'session-'.$label, 'subject' => $subject, 'current' => false, 'client' => ['label' => $label]];
    });

    it('replaces a held session without provenance on 0.7.1 however far its end, then marks the replacement and renews it no more', function (): void {
        connServer('0.7.1', clients: [($this->row)($this->old->client_label, 'one-time-token')]);

        $admitted = app(ConnSessionLifetime::class)->migrate($this->hostServer);

        $renewal = holdOperation($this->phone, $this->hostServer);
        expect($admitted)->toBe([$renewal->id])
            ->and($renewal->input)->toMatchArray(['renews_pairing_id' => $this->old->id, 'provenance_upgrade' => true]);
        endHold($renewal);
        $replacement = ConnPairing::query()->findOrFail($renewal->target_id);
        expect($this->old->fresh())->withdrawn_at->not->toBeNull()
            ->and(revokes()[0]->input['pairing_ids'])->toBe([$this->old->id]);

        Http::swap(new HttpFactory);
        connServer('0.7.1', clients: [($this->row)($replacement->client_label, 'orbit-held-session')]);
        $holds = Operation::query()->where('kind', 'conn.session_hold')->count();
        expect(app(ConnSessionLifetime::class)->migrate($this->hostServer))->toBe([])
            ->and($replacement->fresh()->orbit_held)->toBeTrue()
            ->and(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe($holds);
        expect(app(ConnSessionLifetime::class)->migrate($this->hostServer))->toBe([]);
    });

    it('replaces it from the hourly sweep when the server was upgraded without registering again', function (): void {
        connServer('0.7.1', clients: [($this->row)($this->old->client_label, 'one-time-token')]);

        $admitted = app(ConnHeldSessionSweep::class)->run();

        expect($admitted)->toBe([holdOperation($this->phone, $this->hostServer)->id])
            ->and(holdOperation($this->phone, $this->hostServer)->input['renews_pairing_id'])->toBe($this->old->id);
    });

    it('leaves a held session without provenance alone on 0.7.0, with no client list read and no renewal', function (): void {
        $seen = connServer('0.7.0', clients: [($this->row)($this->old->client_label, 'one-time-token')]);
        $holds = Operation::query()->where('kind', 'conn.session_hold')->count();

        expect(app(ConnSessionLifetime::class)->migrate($this->hostServer))->toBe([])
            ->and(app(ConnHeldSessionSweep::class)->run())->toBe([])
            ->and(collect($seen->getArrayCopy())->pluck('path')->contains('/api/auth/clients'))->toBeFalse()
            ->and(Operation::query()->where('kind', 'conn.session_hold')->count())->toBe($holds)
            ->and($this->old->fresh()->orbit_held)->toBeFalse();
    });

    it('renews no session that a provenance renewal made when the server still gives it none', function (): void {
        connServer('0.7.1', clients: [($this->row)($this->old->client_label, 'one-time-token')]);
        endHold(app(ConnSessionLifetime::class)->migrate($this->hostServer) === [] ? throw new RuntimeException('no renewal') : holdOperation($this->phone, $this->hostServer));
        $replacement = ConnPairing::query()->where('held', true)->whereNull('withdrawn_at')->sole();
        $replacement->forceFill(['session_expires_at' => now()->addDays(3650)])->save();

        Http::swap(new HttpFactory);
        connServer('0.7.1', clients: [($this->row)($replacement->client_label, 'one-time-token')]);

        expect(app(ConnSessionLifetime::class)->migrate($this->hostServer))->toBe([])
            ->and($replacement->fresh())->orbit_held->toBeFalse()->withdrawn_at->toBeNull();
    });
});

describe('an extension attempt that overlaps an earlier one, with the hourly tick disabled', function (): void {
    it('keeps the mark set while the later attempt calls extend, whatever the earlier attempt hears', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->environment));
        $held = ConnPairing::query()->where('held', true)->sole();
        $calls = 0;
        $during = null;
        Http::fake(function (Request $request) use ($held, &$calls, &$during) {
            if (parse_url($request->url(), PHP_URL_PATH) === '/health') {
                return Http::response(['server' => 'conn-server', 'version' => '0.5.0']);
            }
            if (($request->header('Authorization')[0] ?? null) !== 'Bearer held-session-sentinel') {
                return Http::response(['code' => 'operation_forbidden', 'reason' => 'operation_forbidden'], 409);
            }
            $calls++;
            if ($calls === 1) {
                // A second migrate takes the claim while the first attempt waits for its answer.
                app(ConnSessionLifetime::class)->migrate($this->environment);
            } else {
                $during = ConnPairing::query()->findOrFail($held->id)->extending_at;
            }

            return Http::response(['code' => 'rate_limited', 'reason' => 'rate_limited'], 429);
        });

        app(ConnSessionLifetime::class)->migrate($this->environment);

        expect($calls)->toBe(2)->and($during)->not->toBeNull()
            // Neither refusal may clear the mark: the first lost its claim, and the second did not raise it.
            ->and($held->fresh()->extending_at)->not->toBeNull();
    });
});

describe('the final tightenings of the held-session review', function (): void {
    beforeEach(function (): void {
        $this->hostServer = heldHostServer($this->host);
        $this->hostServer->forceFill(['admin_session_expires_at' => now()->addDays(3650)])->save();
        $this->row = fn (string $label, string $subject = 'one-time-token'): array => ['sessionId' => 'session-'.$label, 'subject' => $subject, 'current' => false, 'client' => ['label' => $label]];
        $this->register = fn (): ConnEnvironment => app(RegisterConnEnvironmentAction::class)
            ->execute($this->host, new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', 'private-admin-host'));
    });

    it('keeps a held revoke owed when Swamp could not read the inventory, as a row missing its subject leaves it', function (): void {
        readHeld($this->phone, $this->environment)->assertStatus(202);
        $unknown = endHold(holdOperation($this->phone, $this->environment), 'failed', 'conn.pairing_outcome_unknown');

        expect(endRevokeReceipt(revokes()[0], [], 'conn.revocation_failed')->error_code)->toBe('conn.revocation_failed')
            ->and(ConnPairing::query()->findOrFail($unknown->target_id))->withdrawn_at->not->toBeNull()->revoked_at->toBeNull();
    });

    it('refuses a registration with a bearer whose logout is claimed before it asks the server', function (): void {
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        ConnOwedGatewayRevoke::query()->sole()->forceFill(['logout_started_at' => now()])->save();
        $asked = false;
        app()->instance(T3ServerClient::class, hostT3ClientDuring(function () use (&$asked): void {
            $asked = true;
        }));

        expect(fn () => ($this->register)())
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.session_revoking')->and($error->status)->toBe(409));
        expect($asked)->toBeFalse();
    });

    it('answers conn.session_revoking, not conn.session_rejected, when the logout finished while the server checked the bearer', function (): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $held = ConnPairing::query()->where('held', true)->sole();
        app(UnregisterConnEnvironmentAction::class)->execute($this->phone, 'env-host');
        $owed = ConnOwedGatewayRevoke::query()->sole();
        app()->instance(T3ServerClient::class, hostT3ClientDuring(function () use ($owed, $held): void {
            connServer('0.5.0', clients: [($this->row)($held->client_label)]);
            app(ConnSessionLifetime::class)->revokeOwed($owed);
        }, rejects: true));

        expect(fn () => ($this->register)())
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.session_revoking')->and($error->status)->toBe(409));
        expect(ConnOwedGatewayRevoke::query()->count())->toBe(0);

        // A bearer the Gateway never logged out keeps its own answer.
        app()->instance(T3ServerClient::class, hostT3ClientDuring(fn () => null, rejects: true));
        expect(fn () => app(RegisterConnEnvironmentAction::class)->execute($this->host,
            new RegisterConnEnvironmentData('env-host', 'host', 'http://10.44.1.1:3773', 'private-admin-other')))
            ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('conn.session_rejected'));
    });

    it('renews a healthy session without provenance before twenty whose last provenance renewal failed', function (): void {
        $clients = [];
        $pairings = [];
        foreach (range(1, 21) as $index) {
            $node = heldNode('node-'.$index, '10.44.2.'.$index);
            NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $this->host->id]);
            $pairing = ConnPairing::query()->create(['node_id' => $node->id, 'conn_environment_id' => $this->hostServer->id, 'held' => true,
                'client_label' => 'node-'.$index.' via Orbit prov'.str_pad((string) $index, 4, '0', STR_PAD_LEFT), 'session' => 'held-'.$index,
                'session_expires_at' => now()->addDays(3650), 'expires_at' => now()->addMinutes(5)]);
            $pairings[] = $pairing;
            $clients[] = ($this->row)($pairing->client_label);
            // The first twenty failed their provenance renewal on an earlier tick.
            if ($index <= 20) {
                Operation::query()->create(['kind' => 'conn.session_hold', 'target_type' => 'conn_pairing', 'target_id' => $pairing->id + 1000,
                    'node_id' => SwampNodeFixture::Id, 'status' => OperationStatus::Failed, 'finished_at' => now(),
                    'input' => ['conn_environment_id' => $this->hostServer->id, 'caller_node_id' => $node->id, 'renews_pairing_id' => $pairing->id, 'provenance_upgrade' => true]]);
            }
        }
        connServer('0.7.1', clients: $clients);

        $admitted = app(ConnHeldSessionSweep::class)->run();

        $renewed = Operation::query()->whereIn('id', $admitted)->get()->map(fn (Operation $operation): int => $operation->input['renews_pairing_id']);
        expect($admitted)->toHaveCount(ConnHeldSessionSweep::PerTick)
            ->and($renewed->contains($pairings[20]->id))->toBeTrue()
            ->and($renewed->first())->toBe($pairings[20]->id);
    });

    it('leaves a held session alone on a 0.7.1 prerelease, burning no provenance renewal, then replaces it on the release', function (string $prerelease): void {
        endHold(app(AdmitConnSessionHoldAction::class)->hold($this->phone, $this->hostServer));
        $old = ConnPairing::query()->where('held', true)->sole();
        $old->forceFill(['session_expires_at' => now()->addDays(3650)])->save();
        $seen = connServer($prerelease, clients: [($this->row)($old->client_label)]);

        expect(app(ConnSessionLifetime::class)->migrate($this->hostServer))->toBe([])
            ->and(collect($seen->getArrayCopy())->pluck('path')->contains('/api/auth/clients'))->toBeFalse()
            ->and(Operation::query()->where('input->provenance_upgrade', true)->exists())->toBeFalse();

        foreach (['0.7.1', '0.7.1+build.7'] as $release) {
            Http::swap(new HttpFactory);
            connServer($release, clients: [($this->row)($old->client_label)]);
            app(ConnSessionLifetime::class)->migrate($this->hostServer);
        }
        expect(Operation::query()->where('input->provenance_upgrade', true)->sole()->input['renews_pairing_id'])->toBe($old->id);
    })->with(['a release candidate' => ['0.7.1-rc.1'], 'an alpha' => ['0.7.1-alpha'], 'a build of the prerelease' => ['0.7.1-rc.2+sha.5']]);

    it('orders Conn Server releases by SemVer', function (string $version, bool $atLeast): void {
        expect(ConnSessionLifetime::atLeast($version, '0.7.1'))->toBe($atLeast);
    })->with([
        ['0.7.1', true], ['0.7.2', true], ['0.8.0', true], ['1.0.0', true], ['0.7.2-rc.1', true],
        ['0.7.1-rc.1', false], ['0.7.0', false], ['0.6.9', false], ['0.10.0', true], ['0.7.10', true],
        ['0.7.1+build.7', true], ['0.7.1-rc.1+build.7', false], ['0.7.0+build.7', false],
    ]);

    it('reads no server for provenance when expiring renewals already spent the tick', function (): void {
        foreach (range(1, ConnHeldSessionSweep::PerTick) as $index) {
            $node = heldNode('due-'.$index, '10.44.3.'.$index);
            NodeAccess::query()->create(['consumer_node_id' => $node->id, 'serving_node_id' => $this->host->id]);
            ConnPairing::query()->create(['node_id' => $node->id, 'conn_environment_id' => $this->hostServer->id, 'held' => true,
                'client_label' => 'due-'.$index.' via Orbit due'.str_pad((string) $index, 5, '0', STR_PAD_LEFT), 'session' => 'due-'.$index,
                'session_expires_at' => now()->addDays(3), 'expires_at' => now()->addMinutes(5)]);
        }
        $seen = connServer('0.7.1');

        $admitted = app(ConnHeldSessionSweep::class)->run();

        expect($admitted)->toHaveCount(ConnHeldSessionSweep::PerTick)
            ->and($seen->getArrayCopy())->toBe([]);
    });
});
