<?php

declare(strict_types=1);

namespace App\Domain\DatabaseConnections;

use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

final class DatabaseWriteFence
{
    /** Called inside the same transaction that changes or removes the connection. */
    public static function assertIdle(DatabaseConnection $connection): void
    {
        if (DB::connection()->getDriverName() === 'sqlite') {
            // Reserve the writer before checking whether the Rust Gateway admitted a write.
            DB::table('database_connections')->whereRaw('0')->update(['id' => DB::raw('id')]);
        }
        if (Operation::query()->where('kind', 'database.write')->where('target_type', 'database_connection')
            ->where('target_id', $connection->id)
            ->where(fn ($query) => $query->whereNotNull('lock_key')
                ->orWhereIn('status', [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting]))->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
        }
    }
}
