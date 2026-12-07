<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Domain\ConnProviderStarts;
use Orbit\Extensions\Conn\Domain\RustConnOperations;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

final class ConnProofFailure extends RuntimeException {}

/** Fail without emitting a credential or provider response. */
function check(bool $passed, string $step): void
{
    if (! $passed) {
        throw new ConnProofFailure($step);
    }
}

try {
    $leg = $argv[4] ?? null;
    $live = $leg !== null;
    $admin = $live ? json_decode(file_get_contents($leg.'/admin.json'), true, flags: JSON_THROW_ON_ERROR)['token'] : 'fixture-admin-token';
    $caller = $live ? '192.0.2.2' : '127.0.0.2';
    $rust = $argv[2] === 'rust';
    if (! $rust) {
        $token = trim(file_get_contents(getenv('SWAMP_SERVER_TOKEN_FILE')));
        config(['swamp.run_token' => $token, 'swamp.read_token' => $token]);
    }
    app(ExtensionStore::class)->set('conn', true);
    $node = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'conn-fixture', 'wireguard_ip' => $caller, 'public_ssh_host' => $caller, 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $project = Project::query()->create(['name' => 'Conn proof', 'slug' => 'conn-proof', 'repository_url' => 'https://example.test/fixture', 'default_branch' => 'main', 'root' => '.']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'conn-fixture',
        'checkout_path' => '/fixture/never-used', 'status' => InstanceState::Active]);
    $environment = ConnEnvironment::query()->create(['environment_id' => 'conn-fixture', 'label' => 'fixture', 'url' => $argv[1],
        'node_id' => $node->id, 'admin_session' => $admin, 'admin_session_expires_at' => now()->addHour(), 'registered_at' => now()]);
    $environment->forceFill(['instance_id' => $instance->id])->save();
    $path = '/api/v1/conn/environments/'.$environment->environment_id;
    $observed = [];
    $gateway = $argv[3];
    $call = static function (string $method, string $url, int $status, ?array $payload = null, ?string $key = null, bool $private = false) use ($gateway, $live, $argv): array {
        if ($live) {
            $command = ['sudo', '-n', 'nsenter', '-t', $argv[5], '-n', 'runuser', '-u', 'orbit', '--',
                'curl', '--noproxy', '*', '--silent', '--show-error', '--max-time', '12', '--write-out', "\n%{http_code}\n%header{cache-control}",
                '-H', 'Accept: application/json', '-X', $method];
            if ($method === 'POST') {
                array_push($command, '-H', 'Content-Type: application/json', '--data-binary', '@-');
            }
            if ($key !== null) {
                array_push($command, '-H', 'Idempotency-Key: '.$key);
            }
            $command[] = $argv[6].$url;
            $request = new Symfony\Component\Process\Process($command);
            $request->setInput(json_encode($payload ?? (object) [], JSON_THROW_ON_ERROR));
            $request->run();
            check($request->isSuccessful(), 'WireGuard HTTP transport');
            [$raw, $code, $cache] = explode("\n", rtrim($request->getOutput(), "\r"), 3);
            $body = $raw === '' ? [] : json_decode($raw, true, flags: JSON_THROW_ON_ERROR);
            check(! $private || str_contains($cache, 'no-store'), 'private Gateway cache control');
            check((int) $code === $status, $url.' HTTP '.$code.' '.($body['error']['code'] ?? ''));

            return $body['data'] ?? [];
        }
        $client = Http::acceptJson()->withoutRedirecting()->connectTimeout(2)->timeout(12)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_INTERFACE => '127.0.0.2']]);
        if ($key !== null) {
            $client->withHeader('Idempotency-Key', $key);
        }
        $response = $client->send($method, $gateway.$url, $method === 'POST' ? ['json' => $payload ?? (object) []] : []);
        $body = $response->json();
        check($response->status() === $status, $url.' HTTP '.$response->status().' '.($body['error']['code'] ?? ''));
        return $body['data'] ?? [];
    };
    $run = static function (string $kind, string $route, string $method = 'POST', ?array $payload = null, ?string $scenario = null, ?string $failure = null) use ($call, $rust, $live, &$observed): Operation {
        $key = $method === 'POST' ? ($scenario ?? $kind) : null;
        $admitted = $call($method, $route, 202, $payload, $key);
        $operation = Operation::query()->findOrFail($admitted['id']);
        check($operation->kind === $kind && ($operation->state['engine']['owner'] ?? null) === ($rust ? 'rust' : null), $kind.' owner');
        if ($rust && in_array($kind, ['conn.pairing_create', 'conn.pairing_revoke'], true) && getenv('CONN_PROOF_PUBLIC_CLEANUP') === '1') {
            check(($operation->state['engine']['conn_public_admission'] ?? false) === true, $kind.' public ingress');
            app(ConnProviderStarts::class)->dispatch();
        }
        $direct = app(DirectOperation::class);
        $until = microtime(true) + 35;
        do {
            $operation->refresh();
            $runId = $operation->state['swamp_run_id'] ?? '';
            if ($rust ? $operation->status->terminal() : Illuminate\Support\Str::isUuid($runId)) {
                break;
            }
            if ($operation->status->terminal() || microtime(true) >= $until) {
                throw new ConnProofFailure($kind.' dispatch '.$operation->status->value.' '.($operation->error_code ?? ''));
            }
            usleep(100_000);
        } while (true);
        if (! $rust) {
            $selector = $direct->definition($kind, $operation->operation_version)['terminal_result'];
            $until = microtime(true) + 35;
            do {
                try {
                    app(SwampCommandStep::class)->projectTerminal($operation, ['id' => $runId], $selector);
                    break;
                } catch (App\Infrastructure\Swamp\SwampTerminalReadUnavailable $e) {
                    if (microtime(true) >= $until) {
                        throw $e;
                    }
                    usleep(100_000);
                }
            } while (true);
        }
        $operation->refresh();
        $expected = $failure === null ? OperationStatus::Succeeded : OperationStatus::Failed;
        check($operation->status === $expected && $operation->error_code === $failure, $kind.' terminal '.($operation->error_code ?? ''));
        if ($rust) {
            app(RustConnOperations::class)->run($operation->id);
            $operation->refresh();
        }
        check(! isset($operation->state['engine']['conn_admin_snapshot']) && ! isset($operation->state['engine']['conn_attempts']), $kind.' retirement');
        if ($key !== null) {
            check($call($method, $route, 202, $payload, $key)['id'] === $operation->id, $kind.' HTTP replay');
        }
        $read = $call('GET', '/api/v1/conn/operations/'.$operation->id, 200);
        check($read['id'] === $operation->id && $read['status'] === $expected->value, $kind.' public poll');
        $result = $read['result'];
        check(! str_contains(json_encode($result, JSON_THROW_ON_ERROR), 'fixture-link-credential')
            && ! str_contains(json_encode($result, JSON_THROW_ON_ERROR), 'fixture-held-session'), $kind.' public result redaction');
        if ($live && isset($result['pairing_link_id'])) {
            check(is_string($result['pairing_link_id']) && $result['pairing_link_id'] !== '', $kind.' link identity');
            $result['pairing_link_id'] = 'observed';
        }
        unset($result['expires_at'], $result['link_expires_at'], $result['session_expires_at']);
        $observed[$scenario ?? $kind] = ['status' => $read['status'], 'result' => $result];

        return $operation;
    };

    if ($live) {
        $denied = Http::acceptJson()->withOptions(['proxy' => ''])->get($gateway.$path.'/pairings');
        check($denied->status() === 403 && $denied->json('error.code') === 'peer.identity_unknown', 'unregistered ingress denied');
    }
    $issued = $run('conn.pairing_create', $path.'/pairings');
    $pairing = ConnPairing::query()->findOrFail($issued->target_id);
    $provider = Http::withoutRedirecting()->withOptions(['proxy' => ''])->acceptJson()->timeout(5);
    $authenticated = static function (string $token) use ($provider, $argv): bool {
        $response = (clone $provider)->withToken($token)->get($argv[1].'/api/auth/session');
        check($response->status() === 200 && is_bool($response->json('authenticated')), 'Conn auth session descriptor');

        return $response->json('authenticated');
    };
    check(($live ? is_string($pairing->credential) && $pairing->credential !== '' : $pairing->credential === 'fixture-link-credential') && ! isset($issued->result['private_result']), 'pairing credential custody');

    if ($live) {
        $revealed = $call('GET', $path.'/pairings/'.$pairing->id, 200, private: true);
        parse_str(parse_url($revealed['pairing_url'], PHP_URL_FRAGMENT), $fragment);
        check(($fragment['token'] ?? null) === $pairing->credential, 'owner reveals the issued credential');
        $call('GET', $path.'/pairings/'.$pairing->id, 409);
        check($pairing->refresh()->credential === null, 'one-time reveal removed the credential');
        $device = (clone $provider)->asForm()->post($argv[1].'/oauth/token', [
            'grant_type' => 'urn:ietf:params:oauth:grant-type:token-exchange',
            'subject_token_type' => 'urn:t3:params:oauth:token-type:environment-bootstrap',
            'requested_token_type' => 'urn:ietf:params:oauth:token-type:access_token',
            'subject_token' => $fragment['token'],
        ]);
        check($device->successful() && is_string($device->json('access_token')), 'live pairing redemption HTTP '.$device->status());
        check($authenticated($device->json('access_token')), 'live pairing session');
    }
    $held = $run('conn.session_hold', $path.'/session', 'GET');
    $heldSession = ConnPairing::query()->findOrFail($held->target_id)->session;
    check(($live ? is_string($heldSession) && $authenticated($heldSession) : $heldSession === 'fixture-held-session')
        && ! isset($held->result['private_result']), 'held credential custody');

    if ($live) {
        $heldRead = $call('GET', $path.'/session', 200, private: true);
        check(($heldRead['access_token'] ?? null) === $heldSession, 'owner retrieves the held session');
    }
    $revoke = $run('conn.pairing_revoke', $path.'/pairings/revoke', payload: ['pairing_id' => $pairing->id]);
    check($revoke->result['revoked_sessions'] === 1 && $pairing->refresh()->revoked_at !== null && $pairing->credential === null, 'pairing revocation');

    if ($live) {
        $old = 'proof-refused-'.(string) Str::uuid();
        check(! $authenticated($device->json('access_token')), 'live device revoked');
        $unmatchedEnvironment = ConnEnvironment::query()->create([
            'environment_id' => 'conn-unmatched', 'label' => 'unmatched', 'url' => $argv[1],
            'node_id' => $node->id, 'admin_session' => $admin, 'admin_session_expires_at' => now()->addHour(),
            'registered_at' => now(),
        ]);
        $unmatchedPath = '/api/v1/conn/environments/'.$unmatchedEnvironment->environment_id;
        $undelivered = $run('conn.pairing_create', $unmatchedPath.'/pairings', scenario: 'undelivered_pairing');
        $pending = ConnPairing::query()->findOrFail($undelivered->target_id);
        $pendingCredential = $pending->credential;
        $run('conn.pairing_revoke', $unmatchedPath.'/pairings/revoke', payload: ['pairing_id' => $pending->id],
            scenario: 'pairing_revoke_unmatched', failure: 'conn.revocation_unmatched');
        check(is_string($pendingCredential) && $pending->refresh()->credential === $pendingCredential && $pending->revoked_at === null,
            'unmatched revoke preserved the undelivered pairing');
        $pendingRedeemed = (clone $provider)->asForm()->post($argv[1].'/oauth/token', [
            'grant_type' => 'urn:ietf:params:oauth:grant-type:token-exchange',
            'subject_token_type' => 'urn:t3:params:oauth:token-type:environment-bootstrap',
            'requested_token_type' => 'urn:ietf:params:oauth:token-type:access_token',
            'subject_token' => $pendingCredential,
        ]);
        check($pendingRedeemed->successful() && is_string($pendingRedeemed->json('access_token')), 'unmatched revoke preserved the provider link');


        $holdInstance = $instance->replicate();
        $holdInstance->forceFill(['name' => 'conn-refused-hold', 'checkout_path' => '/fixture/never-used-hold'])->save();
        $unmatchedEnvironment->forceFill(['admin_session' => $old, 'instance_id' => $holdInstance->id])->save();
        $holdRefused = $run('conn.session_hold', $unmatchedPath.'/session', 'GET', scenario: 'session_hold_refused', failure: 'conn.session_rejected');
        check(ConnPairing::query()->findOrFail($holdRefused->target_id)->session === null && $authenticated($heldSession),
            'answered hold refusal did not replace or revoke a session');
        $environment->forceFill(['admin_session' => $old])->save();
        $refused = $run('conn.pairing_create', $path.'/pairings', scenario: 'pairing_create_refused', failure: 'conn.session_rejected');
        check(ConnPairing::query()->findOrFail($refused->target_id)->credential === null, 'refusal did not store a credential');

        $environment->forceFill(['admin_session' => $admin, 'url' => 'http://127.0.0.1:'.trim(file_get_contents($leg.'/drop-issue-port'))])->save();
        $unknown = $run('conn.pairing_create', $path.'/pairings', scenario: 'pairing_create_reply_lost', failure: 'conn.pairing_outcome_unknown');
        $lost = ConnPairing::query()->findOrFail($unknown->target_id);
        check($lost->credential === null && $lost->pairing_link_id === null, 'lost reply did not store a credential');
        $replies = file($leg.'/dropped-issue', FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
        check(is_array($replies) && count($replies) === 1 && preg_match('/^2[0-9]{2}$/D', $replies[0]) === 1, 'one successful Conn issue despite reply loss');

        $unmatchedEnvironment->forceFill(['admin_session' => $admin, 'url' => 'http://127.0.0.1:'.trim(file_get_contents($leg.'/drop-redeem-port'))])->save();
        $lostHold = $run('conn.session_hold', $unmatchedPath.'/session', 'GET', scenario: 'session_hold_reply_lost', failure: 'conn.session_outcome_unknown');
        $pairing = ConnPairing::query()->findOrFail($lostHold->target_id);
        $revokes = Operation::query()->where('kind', 'conn.pairing_revoke')
            ->where('input->conn_environment_id', $unmatchedEnvironment->id)
            ->whereJsonContains('input->pairing_ids', $pairing->id)->get(['status']);
        check($revokes->count() === 1, 'uncertain redemption admitted exactly one owed revoke');
        // Settlement clears withdrawn_at when the worker finishes the owed revoke.
        $revokeCompleted = $pairing->revoked_at !== null && $revokes->sole()->status === OperationStatus::Succeeded;
        check($pairing->session === null && ($pairing->withdrawn_at !== null || $revokeCompleted),
            'uncertain redemption withdrew the hold or completed its owed revoke');
        $redeemReplies = file($leg.'/dropped-redeem', FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
        check(is_array($redeemReplies) && count($redeemReplies) === 1 && preg_match('/^2[0-9]{2}$/D', $redeemReplies[0]) === 1, 'one successful Conn redemption despite reply loss');

        check(Operation::query()->count() === 10, 'one operation per mutation');
        echo json_encode(['operations' => $observed, 'live_sessions_verified' => true], JSON_THROW_ON_ERROR)."\n";
        exit(0);
    }
    $counts = Http::withoutRedirecting()->withOptions(['proxy' => ''])->withToken('fixture-admin-token')->get($argv[1].'/counts')->json();
    check($counts === ['issue' => 2, 'redeem' => 1, 'session' => 1, 'link' => 1, 'inventory' => 1], 'provider call counts');
    check(Operation::query()->count() === 3, 'one operation per mutation');
    echo json_encode(['operations' => $observed, 'provider_calls' => $counts], JSON_THROW_ON_ERROR)."\n";
} catch (Throwable $e) {
    $message = $e instanceof ConnProofFailure ? $e->getMessage() : get_class($e);
    fwrite(STDERR, $message.' at '.basename($e->getFile()).':'.$e->getLine().' (status '.$e->getCode().")\n");
    exit(1);
}
