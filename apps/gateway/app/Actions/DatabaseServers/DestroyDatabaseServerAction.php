<?php

declare(strict_types=1);

namespace App\Actions\DatabaseServers;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseServer;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Refuses removal when the request did not reach the Rust Gateway. */
final readonly class DestroyDatabaseServerAction
{
    public function execute(DatabaseServer $server): never
    {
        DB::transaction(function () use ($server): never {
            $server = DatabaseServer::query()->whereKey($server->id)->firstOrFail();
            if ($server->databaseConnections()->exists()) {
                throw new ResourceOperationException('database.server_in_use', 'The server still holds databases. Destroy their connections first.', 409);
            }
            $pending = Operation::query()->whereIn('kind', ['database_server.create', 'database_server.destroy'])->where('target_type', 'database_server')
                ->where('target_id', $server->id)->whereNotIn('status', OperationStatus::terminalValues())->value('kind');
            if ($pending !== null) {
                throw new ResourceOperationException('database.server_busy', $pending === 'database_server.create'
                    ? 'The server has an unfinished create intent.' : 'The server has an unfinished removal intent.', 409);
            }
            $process = $server->process;
            EngineTargetFence::processesFree($process === null ? [] : [$process->id]);
            throw new ResourceOperationException('database.executor_unavailable',
                'The Node cannot run this database server removal on its executor.', 409);
        });
    }
}
