<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Integrations\IntegrationAvailability;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

final readonly class AdmitConnCleanupAction
{
    public const string Kind = 'conn.gateway_sessions_revoke';

    private const int AdmissionBudgetSeconds = 10;

    public function execute(ConnEnvironment $environment, Node $caller, bool $deferred = false): ?Operation
    {
        IntegrationAvailability::assertKind(self::Kind);
        $socket = config()->string('orbit.rust_engine_socket');
        if (! str_starts_with($socket, '/')) {
            throw self::unavailable();
        }
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)
                ->timeout(self::AdmissionBudgetSeconds + RustEngineWorker::CredentialAdmissionGraceSeconds)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->post('http://127.0.0.1/engine/credential-admission', [
                    'request_id' => (string) Str::uuid(), 'caller' => $caller->id, 'replay' => null,
                    'operation' => ['kind' => 'conn_gateway_sessions_revoke', 'environment' => $environment->id,
                        'deadline' => (int) (microtime(true) * 1000) + self::AdmissionBudgetSeconds * 1000, 'deferred' => $deferred],
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        if ($reply->status() === 204) {
            return null;
        }
        if ($reply->status() === 202 && is_int($id = $reply->json('data.id'))) {
            return Operation::query()->findOrFail($id);
        }
        if ($reply->conflict() && is_string($code = $reply->json('error.code')) && is_string($message = $reply->json('error.message'))) {
            throw new ResourceOperationException($code, $message, 409);
        }

        throw self::unavailable();
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('conn.executor_unavailable', 'The Gateway Node cannot run this revocation on its executor.', 409);
    }
}
