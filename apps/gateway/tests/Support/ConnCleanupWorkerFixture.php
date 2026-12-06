<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Conn\Actions\AdmitConnCleanupAction;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

/** A test double for the worker boundary. The standalone job exercises real admission and execution. */
final readonly class ConnCleanupWorkerFixture
{
    public static function fake(): void
    {
        config(['orbit.rust_engine_socket' => '/test/engine.sock']);
        Http::fake(['*/engine/credential-admission' => self::admit(...)]);
    }

    private static function admit(Request $request): mixed
    {
        $operation = $request['operation'];
        if (($operation['kind'] ?? null) !== 'conn_gateway_sessions_revoke') {
            return Http::response([], 400);
        }
        $environment = ConnEnvironment::query()->find($operation['environment']);
        if ($environment === null || $environment->cleanup_version <= $environment->cleanup_completed_version) {
            return Http::response(status: 204);
        }
        $lock = 'conn_environment:'.$environment->id;
        if (Operation::query()->whereIn('kind', ['conn.pairing_create', 'conn.session_hold'])
            ->where('input->conn_environment_id', $environment->id)->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            return self::refuse('conn.pairing_in_progress', 'A pairing on this server still runs with the earlier session.');
        }
        if (Operation::query()->where('lock_key', $lock)->exists()) {
            return self::refuse('operation.target_busy', 'Another Operation owns this target.');
        }
        $admitted = Operation::query()->create([
            'kind' => AdmitConnCleanupAction::Kind, 'target_type' => 'conn_environment',
            'target_id' => $environment->id, 'node_id' => SwampNodeFixture::Id,
            'status' => OperationStatus::Queued, 'lock_key' => $lock,
            'input' => ['conn_environment_id' => $environment->id, 'cleanup_version' => $environment->cleanup_version,
                'caller_node_id' => $request['caller'], 'intent' => ['url' => $environment->url]],
        ]);
        $admitted->forceFill(['state' => ['swamp_run_id' => EngineRun::runIdOf($admitted->id),
            'engine' => ['owner' => 'rust', 'receipt_plan' => ['kind' => AdmitConnCleanupAction::Kind, 'fence' => $lock]]]])->save();

        return Http::response(['data' => ['id' => $admitted->id]], 202);
    }

    private static function refuse(string $code, string $message): mixed
    {
        return Http::response(['error' => ['code' => $code, 'message' => $message]], 409);
    }
}
