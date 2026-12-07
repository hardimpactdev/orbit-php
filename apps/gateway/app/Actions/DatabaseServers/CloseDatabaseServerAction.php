<?php

declare(strict_types=1);

namespace App\Actions\DatabaseServers;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;

final readonly class CloseDatabaseServerAction
{
    public function execute(DatabaseServer $server): never
    {
        if ($server->driver !== DatabaseDriver::Redis) {
            throw new ResourceOperationException('database.driver_unsupported', 'Only a redis server can close its default user.', 422);
        }
        if ($server->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException('database.server_inactive', 'The Database server is not active.', 409);
        }
        if ($server->databaseConnections->contains(static fn (DatabaseConnection $connection): bool => ! filled($connection->password))) {
            throw new ResourceOperationException('database.server_in_use', 'A connection still has no password. Move its clients first.', 409);
        }

        throw new ResourceOperationException('database.executor_unavailable', 'The Gateway executor cannot close this Database server.', 409);
    }
}
