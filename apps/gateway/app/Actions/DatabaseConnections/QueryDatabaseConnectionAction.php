<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseConnections\DatabaseSqlClassifier;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use App\Models\Operation;

final readonly class QueryDatabaseConnectionAction
{
    public function __construct(
        private DatabaseSqlClassifier $classifier,
        private ReadDatabaseConnectionAction $reads,
    ) {}

    public function execute(DatabaseConnection $connection, string $sql, bool $write): Operation
    {
        $sql = $this->classifier->normalize($sql);
        $this->classifier->assertWriteAllowed($sql, $write);

        if (! $write) {
            return $this->reads->execute($connection, 'query', $sql);
        }
        if ($connection->driver === DatabaseDriver::Redis) {
            throw new ResourceOperationException('database.driver_unsupported', 'Redis does not support SQL.', 422);
        }
        throw new ResourceOperationException('database.executor_unavailable',
            'The Gateway runs database writes only on the executor. Select the database family on the Rust Gateway.', 409);
    }
}
