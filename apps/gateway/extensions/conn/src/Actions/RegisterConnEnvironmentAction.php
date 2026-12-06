<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Orbit\Extensions\Conn\Data\RegisterConnEnvironmentData;
use Orbit\Extensions\Conn\Domain\ConnSessionLifetime;
use Orbit\Extensions\Conn\Domain\T3ServerClient;
use Orbit\Extensions\Conn\Domain\T3ServerException;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnOwedGatewayRevoke;
use SensitiveParameter;
use Throwable;

/**
 * Registers a T3 server. The Gateway checks that the URL serves the named environment and that T3 accepts
 * the admin session the server's host issued, then stores that session encrypted. Registering again from
 * the same Node replaces the session and records a revision for Rust to clean earlier Gateway sessions.
 */
final readonly class RegisterConnEnvironmentAction
{
    /** The client label of the Gateway's own admin session on every T3 server. */
    public const string GATEWAY_CLIENT_LABEL = 'Orbit Gateway';

    /** The scopes the Gateway needs to mint and revoke device sessions. */
    public const array REQUIRED_SCOPES = ['access:read', 'access:write'];

    public function __construct(private T3ServerClient $server, private NodeAccessAuthorizer $access) {}

    public function execute(Node $node, RegisterConnEnvironmentData $data): ConnEnvironment
    {
        // The transaction below refuses any change to this row since this read, so the owner check holds until the write.
        $prior = ConnEnvironment::query()->where('environment_id', $data->environmentId)->first();
        $this->assertMayRegister($node, $prior);
        $revision = $prior?->cleanup_version;
        $marker = $this->cleanupMarker($prior?->id);
        // The owed rows of this bearer before validation. A claimed logout refuses the bearer at once. A logout that finishes during
        // validation deletes its row, and the validation's 401 or the transaction below then refuses the bearer it revoked.
        $owedBefore = $this->owedRows($data, $data->adminSession);
        if ($owedBefore->contains(static fn (ConnOwedGatewayRevoke $row): bool => $row->logout_started_at !== null)) {
            throw self::revoking();
        }
        $owedBefore = $owedBefore->map(static fn (ConnOwedGatewayRevoke $row): int => $row->id)->values()->all();
        $descriptor = $this->server->describe($data->url);

        if ($descriptor->environmentId !== $data->environmentId) {
            throw new ResourceOperationException(
                'conn.environment_mismatch',
                "The T3 server at {$data->url} is environment {$descriptor->environmentId}, not {$data->environmentId}.",
                details: ['served_environment_id' => $descriptor->environmentId],
            );
        }

        try {
            $session = $this->server->session($data->url, $data->adminSession);
        } catch (T3ServerException $error) {
            if ($error->errorCode === 'conn.session_rejected' && $this->revokedSince($data, $data->adminSession, $owedBefore)) {
                throw self::revoking($error);
            }

            throw $error;
        }
        $missing = array_values(array_diff(self::REQUIRED_SCOPES, $session->scopes));
        if ($missing !== []) {
            throw new ResourceOperationException('conn.admin_scope_missing', 'The session is not an admin session. It lacks '.implode(', ', $missing).'.',
                details: ['missing_scopes' => implode(' ', $missing)]);
        }
        $now = Carbon::now();
        $environment = DB::transaction(function () use ($node, $data, $descriptor, $now, $prior, $revision, $marker, $session, $owedBefore): ConnEnvironment {
            $environment = ConnEnvironment::query()->where('environment_id', $data->environmentId)->lockForUpdate()->first()
                ?? new ConnEnvironment(['environment_id' => $data->environmentId]);
            if ($this->cleanupMarker($environment->id) !== $marker || $environment->id !== $prior?->id || ($environment->exists ? $environment->cleanup_version : null) !== $revision) {
                throw new ResourceOperationException('conn.environment_changed', 'The environment changed during session validation. Register again.', 409);
            }
            // An open Conn Operation froze the old URL at its admission and reads the admin session at its start, so a move now would
            // send the new session to the old address.
            if ($environment->exists && $environment->url !== $data->url && $this->running($environment)) {
                throw new ResourceOperationException('operation.target_busy', "A Conn operation runs against {$environment->label} at its registered URL. Register the new URL once it ends.", 409);
            }

            $environment->fill(['label' => $data->label, 'url' => $data->url, 'node_id' => $node->id,
                'server_version' => $descriptor->serverVersion, 'admin_session' => $session->token,
                'admin_session_expires_at' => $session->expiresAt, 'registered_at' => $now,
                'cleanup_version' => $environment->cleanup_version + 1])->save();
            // A host server that registers again with the bearer it kept uses that session again, so the Gateway owes it no logout.
            // The held sessions of the earlier registration stay owed: the reconcile revokes them and then, finding the bearer
            // registered, sends no logout. Once that logout was claimed, or a row of the bearer seen before validation is gone, the
            // bearer may be revoked already, so it is refused ([Unregister a host server](/reference/conn#unregister-a-host-server)).
            if ($this->revokedSince($data, $session->token, $owedBefore)) {
                throw self::revoking();
            }
            foreach ($this->owedRows($data, $session->token) as $row) {
                if (($row->held_labels ?? []) === []) {
                    $row->delete();
                } else {
                    $row->forceFill(['url' => $data->url, 'admin_session_expires_at' => $session->expiresAt])->save();
                }
            }

            DB::afterCommit(function () use ($environment, $node): void {
                try {
                    app(AdmitConnCleanupAction::class)->execute($environment, $node);
                } catch (ResourceOperationException $error) {
                    Log::warning('conn.cleanup_start_failed', ['environment_id' => $environment->environment_id, 'error_code' => $error->errorCode]);
                }
                // The host server's start: a server that takes until-revoked keeps the session (/reference/conn#session-lifetimes).
                app(ConnSessionLifetime::class)->migrate($environment);
            });

            return $environment;
        });

        return $environment;
    }

    /**
     * A server stays with the Node that registered it. Only that Node registers it again; a server whose Node
     * was removed needs Gateway access, so no other Node can take a known environment id. The server of a container
     * Instance is registered by its Instance's flow, so no Node registers it itself.
     */
    private function assertMayRegister(Node $node, ?ConnEnvironment $prior): void
    {
        if ($prior?->instance_id !== null) {
            throw new ResourceOperationException('conn.environment_owned', "Environment {$prior->environment_id} is the T3 server of an Instance; its Instance's flow registers it.", 409);
        }
        if ($prior === null || $prior->node_id === $node->id
            || ($prior->node_id === null && $this->access->hasGatewayAuthority($node))) {
            return;
        }

        throw new ResourceOperationException('conn.environment_owned', "Another Node registered environment {$prior->environment_id}.", 409);
    }

    /**
     * Whether the Gateway logged `$bearer` out, or claimed that logout, since registration first read its owed rows: a row it saw
     * then is gone, or a row now has its logout claimed.
     *
     * @param  array<int, int>  $before  the ids of the rows it read first
     */
    private function revokedSince(RegisterConnEnvironmentData $data, #[SensitiveParameter] string $bearer, array $before): bool
    {
        $owed = $this->owedRows($data, $bearer);

        return array_diff($before, $owed->map(static fn (ConnOwedGatewayRevoke $row): int => $row->id)->all()) !== [] || $owed->contains(static fn (ConnOwedGatewayRevoke $row): bool => $row->logout_started_at !== null);
    }

    private static function revoking(?Throwable $previous = null): ResourceOperationException
    {
        return new ResourceOperationException('conn.session_revoking', 'The Gateway is revoking this admin session on the server. Register with a new admin session.', 409, previous: $previous);
    }

    /**
     * The owed revokes of the server's environment or URL that hold `$bearer`. Sessions are stored encrypted, so only the decrypted
     * rows compare.
     *
     * @return Collection<int, ConnOwedGatewayRevoke>
     */
    private function owedRows(RegisterConnEnvironmentData $data, #[SensitiveParameter] string $bearer): Collection
    {
        return ConnOwedGatewayRevoke::query()->where(static fn (Builder $owed): Builder => $owed->where('environment_id', $data->environmentId)->orWhere('url', $data->url))
            ->get()->filter(static fn (ConnOwedGatewayRevoke $owed): bool => hash_equals($owed->admin_session, $bearer))->values();
    }

    /** Whether a Conn Operation that names the server has not ended. */
    private function running(ConnEnvironment $environment): bool
    {
        return Operation::query()->where('kind', '>=', 'conn.')->where('kind', '<', 'conn/')->whereNotIn('status', OperationStatus::terminalValues())
            ->where(static fn (Builder $query): Builder => $query->where('input->conn_environment_id', $environment->id)
                ->orWhere('lock_key', OperationStore::lockKey('conn_environment', $environment->id)))
            ->exists();
    }

    /** A revocation during validation may revoke the candidate; never store that stale candidate. */
    private function cleanupMarker(?int $environmentId): ?int
    {
        if ($environmentId === null) {
            return null;
        }
        if (Operation::query()->where('lock_key', OperationStore::lockKey('conn_environment', $environmentId))->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'A Conn operation holds this environment.', 409);
        }

        $marker = Operation::query()->whereIn('kind', ['conn.gateway_sessions_revoke', 'conn.pairing_revoke'])
            ->where('input->conn_environment_id', $environmentId)->max('id');

        return $marker === null ? null : ValidatedData::integer($marker);
    }
}
