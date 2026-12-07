<?php

declare(strict_types=1);

namespace App\Actions\DatabaseConnections;

use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\DatabaseConnections\DatabaseConnectionRemovalGuard;
use App\Domain\DatabaseConnections\DatabaseWriteFence;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use Illuminate\Container\Attributes\Tag;
use Illuminate\Support\Facades\DB;

final readonly class DestroyDatabaseConnectionAction
{
    /** @param iterable<DatabaseConnectionRemovalGuard> $guards */
    public function __construct(
        #[Tag(DatabaseConnectionRemovalGuard::class)] private iterable $guards,
        private RecordEventBroadcaster $broadcaster,
    ) {}

    public function execute(DatabaseConnection $connection): void
    {
        if ($connection->targets()->exists()) {
            throw new ResourceOperationException(
                errorCode: 'database.connection_attached',
                message: "Detach Database connection [{$connection->slug}] from every Instance before removing it.",
                status: 409,
            );
        }

        foreach ($this->guards as $guard) {
            $guard->assertRemovable($connection);
        }

        if ($connection->database_server_id !== null) {
            throw new ResourceOperationException('database.executor_unavailable', 'The Gateway executor cannot remove a managed database.', 409);
        }

        DB::transaction(static function () use ($connection): void {
            DatabaseWriteFence::assertIdle($connection);
            $connection->delete();
        });
        $this->broadcaster->broadcast(RecordEventType::DatabaseDeleted, $connection->id, ['id' => $connection->id, 'slug' => $connection->slug]);
    }
}
