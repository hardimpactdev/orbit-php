<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseImport;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;

/** Refuses database imports when the request is not routed to the Rust executor. */
final readonly class ImportDatabaseConnectionAction
{
    /** The route needs Gateway authority, as every database command does; that authority reaches the server's Node too. */
    public function execute(DatabaseConnection $connection, string $file): never
    {
        $server = $connection->server;
        $process = $server?->process;
        if (! in_array($connection->driver, [DatabaseDriver::Mysql, DatabaseDriver::Pgsql], true) || $server === null || $process === null
            || $server->status !== LifecycleStatus::Active || ! is_string($connection->username) || ! is_string($connection->database)
            || ! is_string($connection->password) || $connection->password === '') {
            throw new ResourceOperationException('database.import_unsupported', 'The connection is not a MySQL or PostgreSQL database on an active Database server.', 422);
        }
        DatabaseImport::path($file);

        throw new ResourceOperationException('database.executor_unavailable', 'The Gateway executor cannot import this database.', 409);
    }
}
