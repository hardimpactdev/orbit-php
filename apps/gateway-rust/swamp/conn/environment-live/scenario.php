<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Conn\Actions\RegisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Domain\T3ServerClient;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function check(bool $condition, string $phase): void
{
    if (! $condition) {
        throw new RuntimeException($phase);
    }
}

function settle(int $id, string $kind): Operation
{
    for ($attempt = 0; $attempt < 400; $attempt++) {
        $op = Operation::query()->findOrFail($id);
        check($op->kind === $kind, 'operation-kind');
        if ($op->status->terminal()) {
            check($op->status->value === 'succeeded', 'operation-'.$kind.'-'.($op->error_code ?? $op->status->value));

            return $op;
        }
        usleep(250_000);
    }
    throw new RuntimeException('operation-timeout-'.$kind);
}

[$script, $mode, $dir] = $argv;
try {
    switch ($mode) {
        case 'recipe':
            $recipe = app(CurrentRecipe::class)->currentRecipe()->instances;
            echo InstanceFolderPlan::for($recipe, true)['agent']['version'];
            break;
        case 'keys':
            $keys = sodium_crypto_sign_keypair();
            file_put_contents("$dir/signing", base64_encode(sodium_crypto_sign_secretkey($keys)));
            file_put_contents("$dir/gateway.pub", base64_encode(sodium_crypto_sign_publickey($keys))."\n");
            file_put_contents("$dir/nats.seed", NatsCredentials::newSeed());
            if (is_file("$dir/launch.php")) {
                $recipient = sodium_crypto_box_keypair();
                file_put_contents("$dir/conn.key", sodium_crypto_box_secretkey($recipient));
                file_put_contents("$dir/conn-recipients.json", json_encode([2 => base64_encode(sodium_crypto_box_publickey($recipient))], JSON_THROW_ON_ERROR));
            }
            break;
        case 'seed':
            app(ExtensionStore::class)->set('conn', true);
            [, , , $gatewayIp, $nodeIp, $id, $url] = $argv;
            [, $hostKey] = explode(' ', trim(file_get_contents("$dir/../ssh-host.pub")), 3);
            foreach ([1 => [$gatewayIp, ['gateway', 'vpn']], 2 => [$nodeIp, ['app-dev']], 209 => ['127.0.0.1', ['swamp']]] as $nodeId => [$address, $roles]) {
                if ($nodeId === 209 && is_file("$dir/../staging-host.pub")) {
                    [, $hostKey] = explode(' ', trim(file_get_contents("$dir/../staging-host.pub")), 3);
                }
                $node = Node::withoutEvents(fn () => Node::query()->forceCreate([
                    'id' => $nodeId, 'name' => "proof-node-$nodeId", 'status' => 'active', 'wireguard_ip' => $address,
                    'public_ssh_host' => $address, 'user' => 'orbit', 'platform' => 'linux', 'architecture' => 'x86_64',
                    'instance_bridge' => $nodeId === 2 ? '10.253.99.0/24' : null,
                    'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => $hostKey,
                    'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($hostKey, true), true)), '='),
                ]));
                foreach ($roles as $role) {
                    $node->roles()->create(['role' => $role, 'status' => 'active']);
                }
            }
            $project = Project::query()->create([
                'name' => 'Proof', 'slug' => 'proof', 'repository_url' => 'https://github.com/orbit-fixture/proof.git',
                'default_branch' => 'main', 'source_access' => 'github_app',
            ]);
            $instance = Instance::query()->forceCreate([
                'id' => (int) $id, 'node_id' => 2, 'project_id' => $project->id, 'status' => 'active',
                'name' => 'conn-environment', 'checkout_path' => "/home/orbit/$id", 'root' => '.', 'first_setup_pending' => false,
            ]);
            InstanceRuntime::query()->create([
                'instance_id' => $instance->id, 'node_id' => 2, 'incus_project' => 'orbit-instances',
                'container_name' => "instance-$id", 'bridge_address' => '10.253.99.2', 't3_port' => 3800,
                'container_server' => 'conn', 'runtime_version' => 'fixture', 'agent_version' => trim(file_get_contents("$dir/../recipe")),
                'power_state' => InstanceRuntimePowerState::Running,
            ]);
            $descriptor = app(T3ServerClient::class)->describe($url);
            $issued = json_decode(file_get_contents("$dir/old.session"), true, flags: JSON_THROW_ON_ERROR);
            $session = app(T3ServerClient::class)->session($url, $issued['token']);
            ConnEnvironment::query()->forceCreate([
                'instance_id' => $instance->id, 'node_id' => 2, 'environment_id' => $descriptor->environmentId,
                'url' => $url, 'label' => $descriptor->label, 'server_version' => $descriptor->serverVersion,
                'admin_session' => $session->token, 'admin_session_expires_at' => $session->expiresAt, 'registered_at' => now(),
            ]);
            break;
        case 'bus':
            file_put_contents("$dir/worker.seed", GatewayBus::gatewaySeed());
            $configuration = GatewayBus::config() ?? throw new RuntimeException('bus-configuration');
            file_put_contents("$dir/nats.conf", str_replace('/var/lib/nats', "$dir/jetstream", $configuration));
            break;
        case 'capabilities':
            $bus = app(MachineBus::class);
            if (is_file("$dir/../launch.php")) {
                $required = ['conn.guest_project.inspect', 'conn.guest_thread.send', 'conn.guest_thread.read'];
                check(array_diff($required, $bus->nodeActions(2)) === [], 'executor-launch-actions-missing');
                $recipients = json_decode(file_get_contents("$dir/../conn-recipients.json"), true, flags: JSON_THROW_ON_ERROR);
                $fingerprint = hash('sha256', base64_decode($recipients[2], true));
                check(in_array('conn.guest_thread.recipient.'.$fingerprint, $bus->nodeFeatures(2), true), 'executor-launch-recipient-missing');
                break;
            }
            check(in_array('conn.guest_session.issue', $bus->nodeActions(2), true), 'executor-session-missing');
            check(in_array('systemd.unit.read_guest_processes', $bus->nodeFeatures(2), true), 'executor-processes-missing');
            break;
        case 'subscribe':
            $subscriber = app(SwampRunSubscriber::class);
            while (true) {
                foreach (Operation::query()->whereIn('status', ['queued', 'running', 'waiting'])->pluck('id') as $id) {
                    $subscriber->follow($id);
                }
                $subscriber->pass();
                usleep(100_000);
            }
        case 'observe':
            [, , , $owner, $gateway, $proof] = $argv;
            if ($proof === 'launch') {
                require $dir.'/../launch.php';
                echo json_encode(observeLaunch($gateway, $owner, $argv[6]), JSON_THROW_ON_ERROR)."\n";
                break;
            }
            $http = Http::asJson()->acceptJson()->connectTimeout(2)->timeout(20);
            $environment = ConnEnvironment::query()->sole();
            $initialSession = $environment->admin_session;
            $base = "$gateway/api/v1/conn";
            $client = app(T3ServerClient::class);
            $verdict = ['owner' => $owner];
            $reply = $http->post("$base/environments/{$environment->environment_id}/renew");
            check($reply->status() === 202, 'renew-admission-'.$reply->status().'-'.($reply->json('error.code') ?? 'unknown'));
            $renewal = settle((int) $reply->json('data.id'), 'conn.environment_renew');
            for ($attempt = 0; $attempt < 50; $attempt++) {
                $cleanup = Operation::query()->where('kind', 'conn.gateway_sessions_revoke')->first();
                if ($cleanup instanceof Operation) {
                    break;
                }
                usleep(100_000);
            }
            check($cleanup instanceof Operation, 'cleanup-admission');
            settle($cleanup->id, 'conn.gateway_sessions_revoke');
            $environment->refresh();
            $session = $client->session($environment->url, $environment->admin_session);
            check($session->token !== $initialSession, 'replacement-session-unchanged');
            check($session->expiresAt->greaterThan(now()->addYears(9)), 'replacement-session-expiry');
            check(array_diff(RegisterConnEnvironmentAction::REQUIRED_SCOPES, $session->scopes) === [], 'replacement-session-scopes');
            $scopes = $session->scopes;
            sort($scopes);
            $retired = Http::withToken($initialSession)->get($environment->url.'/api/auth/session');
            check($retired->json('authenticated') === false, 'retired-session-'.$retired->status());
            $publicRenewal = $http->get("$base/operations/{$renewal->id}");
            check($publicRenewal->ok() && ! str_contains($publicRenewal->body(), $session->token), 'renewal-public-redaction');
            $verdict['renewal'] = ['status' => 'succeeded', 'replacement_authenticated' => true, 'old_credential_revoked' => true,
                'redacted_public_result' => true, 'effective_scopes' => $scopes];
            $operations[] = $renewal;
            foreach ($operations as $op) {
                $engine = $op->state['engine'] ?? [];
                $runId = $op->state['swamp_run_id'] ?? null;
                check($owner === 'rust' ? ($engine['receipt_outcome']['status'] ?? null) === 'succeeded'
                    : Illuminate\Support\Str::isUuid($runId), 'operation-owner');
                $verdict['operations'][$op->kind] = ['id' => $op->id, 'run_id' => $runId];
                if ($owner === 'rust') {
                    $receipt = App\Models\OperationEngineStep::query()->where('operation_id', $op->id)->where('name', 'issue-session')->sole();
                    check($receipt->status === 'done' && $receipt->first_order_expires_ms !== null, 'operation-order-receipt');
                    $verdict['operations'][$op->kind]['receipt_action'] = $receipt->action;
                    $verdict['operations'][$op->kind]['receipt_status'] = $receipt->status;
                }
            }
            echo json_encode($verdict, JSON_THROW_ON_ERROR)."\n";
            break;
        default:
            throw new RuntimeException('unknown-phase');
    }
} catch (Throwable $exception) {
    $message = $exception instanceof App\Domain\Shared\ResourceOperationException ? $exception->errorCode : $exception->getMessage();
    if ($exception instanceof Illuminate\Database\QueryException
        && preg_match('/(?:NOT NULL|UNIQUE) constraint failed: ([a-z0-9_.]+)|no such (?:column|table): ([a-z0-9_.]+)/', $message, $diagnosis)) {
        $message = 'database-'.($diagnosis[1] ?: $diagnosis[2]);
    }
    fwrite(STDERR, 'scenario '.$mode.' failed: '.class_basename($exception).' at '.basename($exception->getFile()).':'.$exception->getLine()
        .(preg_match('/\A[a-z0-9._-]{1,120}\z/', $message) ? " $message" : '')."\n");
    exit(1);
}
