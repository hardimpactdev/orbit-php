<?php

declare(strict_types=1);

namespace App\Actions\DatabaseServers;

use App\Data\DatabaseServers\CreateDatabaseServerData;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;

/** Refuses create when the Rust Gateway does not own the request. */
final readonly class CreateDatabaseServerAction
{
    public function execute(CreateDatabaseServerData $data): Operation
    {
        throw new ResourceOperationException(
            'database.executor_unavailable',
            'The Node cannot run this database create on its executor.',
            409,
        );
    }
}
