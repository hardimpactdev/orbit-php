<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Models\Operation;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\DB;

final class ReleaseDatabaseWriteFenceCommand extends Command
{
    protected $signature = 'database:release-write-fence {operation : The failed MySQL write Operation ID}
        {--confirm-stopped : Confirm the original MySQL session has stopped}';

    protected $description = 'Release the fence of a failed MySQL write after confirming its session stopped.';

    public function handle(OperationStore $store): int
    {
        $argument = $this->argument('operation');
        if (! ctype_digit($argument) || ! $this->option('confirm-stopped')) {
            $this->error('Provide the Operation ID and --confirm-stopped after checking the original MySQL session.');

            return self::FAILURE;
        }

        $released = DB::transaction(function () use ($argument, $store): bool {
            if (DB::connection()->getDriverName() === 'sqlite') {
                DB::table('operations')->whereRaw('0')->update(['id' => DB::raw('id')]);
            }
            $operation = Operation::query()->lockForUpdate()->whereKey($argument)->first();
            $state = $operation->state ?? [];
            $engine = $state['engine'] ?? null;
            if ($operation === null || $operation->kind !== 'database.write' || $operation->lock_key === null
                || $operation->status !== OperationStatus::Failed || $operation->error_code !== 'database.write_outcome_unknown'
                || ($operation->input['driver'] ?? null) !== 'mysql' || ! is_array($engine) || ($engine['hold_resource'] ?? false) !== true) {
                return false;
            }
            $state['engine'] = [...$engine, 'hold_resource' => false, 'write_fence_released_at' => now()->toISOString()];
            $store->change($operation, ['lock_key' => null, 'state' => $state]);

            return true;
        });
        if (! $released) {
            $this->error('The Operation has no failed MySQL write fence to release.');

            return self::FAILURE;
        }

        $this->info("Released the MySQL write fence on Operation {$argument}.");

        return self::SUCCESS;
    }
}
