<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Conn\Jobs\RunRustConnOperation;
use RuntimeException;
use SensitiveParameter;

/** Binds the private provider attempt and feeds its terminal receipt into the ordinary Conn projector. */
final readonly class RustConnOperations
{
    private const array Paths = [
        'conn.pairing_create' => 'pairing-create',
        'conn.pairing_revoke' => 'pairing-revoke',
        'conn.session_hold' => 'session-hold/link',
    ];

    public function __construct(private OperationStore $store, private DirectOperation $direct) {}

    public function socket(): ?string
    {
        $socket = config('orbit.rust_conn_operations_socket');

        return is_string($socket) && str_starts_with($socket, '/') ? $socket : null;
    }

    public static function owns(Operation $operation): bool
    {
        $engine = $operation->state['engine'] ?? null;

        return isset(self::Paths[$operation->kind]) && is_array($engine) && ($engine['owner'] ?? null) === 'rust'
            && is_string($engine['conn_socket'] ?? null);
    }

    /** Called under the server admission lock, before any provider I/O or queue dispatch. */
    public function bind(Operation $operation, string $socket, #[SensitiveParameter] string $adminSession): void
    {
        if (! isset(self::Paths[$operation->kind]) || $operation->operation_version !== 1 || ! $operation->wasRecentlyCreated
            || $operation->status !== OperationStatus::Queued || ! str_starts_with($socket, '/')) {
            throw new RuntimeException('Invalid Conn Rust admission.');
        }
        $state = $operation->state ?? [];
        unset($state['swamp_start']);
        $this->store->change($operation, ['state' => [...$state,
            'swamp_run_id' => EngineRun::runIdOf($operation->id),
            'engine' => ['owner' => 'rust', 'conn_socket' => $socket, 'conn_admin_snapshot' => Crypt::encryptString($adminSession)],
        ]]);
        $this->enqueue($operation);
    }

    public function enqueue(Operation $operation): void
    {
        RunRustConnOperation::dispatch($operation->id)->afterCommit();
    }

    public function run(int $id): void
    {
        $operation = Operation::query()->find($id);
        if ($operation === null || ! self::owns($operation)) {
            return;
        }
        $identity = ['operation_id' => $id, 'run' => EngineRun::runIdOf($id)];
        if (! $operation->status->terminal()) {
            $terminal = $this->request($operation, 'terminal-attempt', $identity, pending: true);
            if ($terminal === null) {
                $this->dispatch($operation, $identity);
                $terminal = $this->request($operation, 'terminal-attempt', $identity);
            }
            $this->settle($operation, ValidatedData::object($terminal));
            $operation->refresh();
        }
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        if (isset($engine['conn_admin_snapshot'])) {
            $this->request($operation, 'retire-attempts', $identity);
        }
    }

    /** @param array{operation_id: int, run: string} $identity */
    private function dispatch(Operation $operation, array $identity): void
    {
        $intent = ValidatedData::object($operation->input['intent']);
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        if (($engine['conn_public_admission'] ?? false) === true) {
            $this->request($operation, self::Paths[$operation->kind], $identity, pending: true);

            return;
        }

        $server = ['url' => $intent['url'], 'admin_session' => Crypt::decryptString(ValidatedData::string($engine['conn_admin_snapshot'] ?? null))];
        $path = self::Paths[$operation->kind];
        if (in_array($operation->kind, ['conn.pairing_create', 'conn.session_hold'], true)) {
            $owner = $this->owner($operation);
            $body = ValidatedData::object(json_decode(ValidatedData::string($intent['request_body']), true, flags: JSON_THROW_ON_ERROR));
            $link = $this->request($operation, $path, ['run' => $identity['run'], 'owner' => $owner, 'server' => $server,
                'label' => $body['label'], 'scopes' => $body['scopes'], 'session_ttl' => $body['sessionTtl'],
                ...isset($body['orbitHeld']) ? ['orbit_held' => $body['orbitHeld']] : []], pending: true);
            if ($operation->kind === 'conn.session_hold' && is_string($link['private_result'] ?? null)) {
                $this->request($operation, 'session-hold/redeem', ['run' => $identity['run'], 'owner' => $owner, 'server' => $server,
                    'private_link' => $link['private_result']], pending: true);
            }

            return;
        }

        $this->request($operation, $path, [...$identity, 'server' => $server, 'pairings' => $intent['pairings'], 'links' => $intent['links']], pending: true);
    }

    /** @return array{operation_id: int, environment_id: int, pairing_id: int, caller_node_id: int} */
    private function owner(Operation $operation): array
    {
        return ['operation_id' => $operation->id, 'environment_id' => ValidatedData::integer($operation->input['conn_environment_id']),
            'pairing_id' => $operation->target_id, 'caller_node_id' => ValidatedData::integer($operation->input['caller_node_id'])];
    }

    /** @param array<string,mixed> $terminal */
    private function settle(Operation $operation, array $terminal): void
    {
        $run = ValidatedData::string($terminal['run_id'] ?? null);
        $status = ValidatedData::string($terminal['status'] ?? null);
        if (($terminal['operation_id'] ?? null) !== $operation->id || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('Invalid Conn Rust terminal identity.');
        }
        $this->direct->assertRun($operation, $run);
        $receipt = ValidatedData::object($terminal['private_receipt'] ?? []);
        $data = ['run_id' => $run, 'status' => $status, 'started_at' => ValidatedData::string($terminal['started_at'] ?? null),
            'finished_at' => now()->toISOString(), 'failure' => ['detail' => $terminal['error_code'] ?? null]];
        $projection = $this->direct->projection($operation);
        if ($projection instanceof ConnPairingProjection || $projection instanceof ConnSessionHoldProjection) {
            $secret = $status === 'succeeded' ? $this->credential($operation, $receipt) : null;
            $capture = $projection instanceof ConnPairingProjection ? 'issued_receipt' : 'held_receipt';
            unset($receipt['private_result']);
            $data['result'] = [$capture => json_encode($receipt, JSON_THROW_ON_ERROR)];
            $projection->applyRust($operation, $data, $secret);

            return;
        }

        if ($operation->kind === 'conn.pairing_revoke') {
            foreach (['session_receipt', 'link_receipt'] as $key) {
                if (isset($receipt[$key])) {
                    $data['result'][$key] = json_encode($receipt[$key], JSON_THROW_ON_ERROR);
                }
            }
        }
        if (! $projection instanceof ConnRevocationProjection) {
            throw new RuntimeException('Invalid Conn Rust projection.');
        }
        $projection->applyRust($operation, $data);
    }

    /** @param array<string,mixed> $receipt */
    private function credential(Operation $operation, array $receipt): string
    {
        $private = ValidatedData::object(json_decode(Crypt::decryptString(ValidatedData::string($receipt['private_result'] ?? null)), true, flags: JSON_THROW_ON_ERROR));
        $owner = ValidatedData::object($private['owner'] ?? null);
        $intent = ValidatedData::object($operation->input['intent']);
        $expectedOwner = $this->owner($operation);
        $expires = $operation->kind === 'conn.session_hold' ? 'link_expires_at' : 'expires_at';
        $purpose = $operation->kind === 'conn.session_hold' ? 'held_session' : 'pairing';
        if (count($owner) !== 4 || ! array_all(array_keys($expectedOwner), static fn (string $key): bool => ($owner[$key] ?? null) === $expectedOwner[$key])
            || ($private['purpose'] ?? null) !== $purpose || ($private['registered_url'] ?? null) !== $intent['url']
            || ($private['link_id'] ?? null) !== ($receipt['pairing_link_id'] ?? null)
            || ($private['link_expires_at'] ?? null) !== ($receipt[$expires] ?? null)) {
            throw new RuntimeException('Invalid Conn Rust credential owner.');
        }

        $credential = ValidatedData::string($private['credential'] ?? null);
        if ($credential === '' || strlen($credential) > 16384) {
            throw new RuntimeException('Invalid Conn Rust credential.');
        }

        return $credential;
    }

    /**
     * @param  array<string,mixed>  $body
     * @return array<string,mixed>|null
     */
    private function request(Operation $operation, string $path, array $body, bool $pending = false): ?array
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $socket = ValidatedData::string($engine['conn_socket'] ?? null);
        $prefix = ($engine['conn_public_admission'] ?? false) === true ? '/engine/conn/' : '/api/v1/private/conn/';
        try {
            $response = Http::withoutRedirecting()->connectTimeout(1)->timeout(20)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeader('X-Orbit-Ingress-Peer', '127.0.0.1')
                ->post('http://127.0.0.1'.$prefix.$path, $body);
        } catch (ConnectionException) {
            throw new RuntimeException('The private Conn Rust listener is unavailable.');
        }
        if ($response->status() === 204 || ($pending && $response->status() === 409)) {
            return null;
        }
        if ($response->status() !== 200) {
            throw new RuntimeException('The private Conn Rust transition did not complete.', $response->status());
        }

        return ValidatedData::object($response->json());
    }
}
