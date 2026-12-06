<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseServers\DatabaseRead;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\DatabaseConnections\DatabaseConnectionInput;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\DatabaseConnection;
use App\Models\Operation;

final readonly class ReadDatabaseConnectionAction
{
    /**
     * A read runs only on the executor, through the Rust Gateway's `database` family (docs/reference/database-connections.md).
     * Without that family the PHP Gateway answers its validation, then refuses: it has no other path, and records nothing.
     */
    public function execute(DatabaseConnection $connection, string $mode, string $sql = '', ?string $table = null): Operation
    {
        if (! $connection->driver->supportsInspection() || ! in_array($mode, ['query', 'tables', 'schema', 'describe'], true)) {
            throw new ResourceOperationException('database.driver_unsupported', 'The connection does not support this inspection.', 422);
        }
        if ($mode === 'query') {
            DatabaseRead::assertReadable($connection->driver, $sql);
        }
        throw new ResourceOperationException('database.executor_unavailable',
            'The Gateway runs database reads only on the executor; select the database family on the Rust Gateway.', 409);
    }

    /**
     * Where a statement runs: in the Database server's container, as the file's owner on the SQLite Node, or on 209 for
     * a registered external database. Returns the Node and the client target.
     *
     * @return array{0: int, 1: array<string, int|string>}
     */
    public function placement(DatabaseConnection $connection, string $sql): array
    {
        $server = $connection->server;
        if ($connection->driver === DatabaseDriver::Sqlite) {
            $input = app(DatabaseConnectionInput::class)->sqlite($connection, $sql);
            [$nodeId, $target] = [$connection->node_id, ['owner' => $input['owner'], 'path' => (string) $input['path']]];
        } elseif ($server !== null) {
            $process = $server->process ?? throw new ResourceOperationException('database.server_command_failed', 'The server has no Process.', 502);
            [$nodeId, $target] = [$server->node_id, ['container' => app(DockerProcessRenderer::class)->containerName($process),
                'user' => (string) $connection->username, 'database' => (string) $connection->database]];
        } else {
            [$nodeId, $target] = [app(SwampSshExecutionInput::class)->identity()['control_node_id'], ['host' => (string) $connection->host,
                'port' => $connection->port ?? ($connection->driver === DatabaseDriver::Pgsql ? 5432 : 3306),
                'user' => (string) $connection->username, 'database' => (string) $connection->database]];
        }
        if ($nodeId === null) {
            throw new ResourceOperationException('database.node_missing', 'The database execution Node is missing.', 422);
        }

        return [$nodeId, $target];
    }
}
