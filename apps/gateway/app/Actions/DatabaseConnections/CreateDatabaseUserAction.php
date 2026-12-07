<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Data\DatabaseConnections\CreateDatabaseUserData;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseDestroySafety;
use App\Domain\DatabaseServers\DatabaseUserPrivileges;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\DatabaseUser;

/** Public validation when the Rust database user route is unavailable. */
final readonly class CreateDatabaseUserAction
{
    public function __construct(
        private DatabaseUserPrivileges $privileges,
    ) {}

    public function execute(
        DatabaseConnection $connection,
        CreateDatabaseUserData $data,
    ): never {
        $server = $connection->server;

        if ($data->replication && ($connection->driver !== DatabaseDriver::Pgsql || ($server instanceof DatabaseServer && $server->driver !== DatabaseDriver::Pgsql))) {
            throw new ResourceOperationException('database.driver_unsupported', 'Replication users require a PostgreSQL Database server.', 422);
        }

        if ($server instanceof DatabaseServer && $server->driver === DatabaseDriver::Redis) {
            throw new ResourceOperationException(
                errorCode: 'database.driver_unsupported',
                message: "Database connection [{$connection->slug}] is on Valkey server [{$server->slug}], where each user is a connection. Run database:create --server instead.",
                status: 422,
            );
        }

        if (! $server instanceof DatabaseServer || ! is_string($connection->database)) {
            throw new ResourceOperationException(
                errorCode: 'database.server_required',
                message: "Database connection [{$connection->slug}] is not on a Database server.",
                status: 422,
            );
        }

        if ($server->driver === DatabaseDriver::Pgsql && ($data->password === '' || preg_match('/[^\x20-\x7e]/', $data->password) === 1)) {
            throw new ResourceOperationException('validation.failed', 'A PostgreSQL password must contain printable ASCII characters.', 422);
        }

        app(DatabaseDestroySafety::class)->assertAcceptsCreates($server);

        // A user belongs to one connection. The server's admin, a system role, the owner of any connection and a user
        // that another connection recorded are someone else's, so their password and grants never change here.
        if ($this->privileges->reserved($server->driver, $data->username)) {
            throw $this->privileges->reservedError($data->username);
        }

        $serverConnections = DatabaseConnection::query()->where('database_server_id', $server->id)->select('id');
        $ownsConnection = DatabaseConnection::query()
            ->where('database_server_id', $server->id)
            ->where('username', $data->username)
            ->exists();

        if ($ownsConnection) {
            throw new ResourceOperationException(
                errorCode: 'database.name_conflict',
                message: "User [{$data->username}] belongs to a connection on Database server [{$server->slug}].",
                status: 409,
            );
        }

        $otherConnectionUser = DatabaseUser::query()
            ->whereIn('database_connection_id', $serverConnections)
            ->where('database_connection_id', '!=', $connection->id)
            ->where('username', $data->username)
            ->exists();

        if ($otherConnectionUser) {
            throw new ResourceOperationException(
                errorCode: 'database.name_conflict',
                message: "User [{$data->username}] belongs to another connection on Database server [{$server->slug}].",
                status: 409,
            );
        }

        throw new ResourceOperationException(
            'database.executor_unavailable',
            'The Node cannot create this database user on its executor.',
            409,
        );
    }
}
