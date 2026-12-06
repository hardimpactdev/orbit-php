<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Activity;
use App\Models\Operation;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

final class ReleaseDatabaseWriteFenceCommand extends Command
{
    protected $signature = 'database:release-write-fence {operation : The failed MySQL write Operation ID}
        {--confirm-stopped : Confirm the original MySQL session has stopped}';

    protected $description = 'Release the fence of a failed MySQL write after confirming its session stopped.';

    public function handle(OperationStore $store, RustEngineWorker $worker): int
    {
        $argument = $this->argument('operation');
        $id = filter_var($argument, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if ($id === false) {
            $this->error('Provide a positive Operation ID.');

            return self::FAILURE;
        }
        $drain = $worker->databaseWriteDrain($id);
        if ($drain !== 'stopped' && ! ($drain === 'login_unavailable' && $this->option('confirm-stopped'))) {
            $this->error(match ($drain) {
                'visible' => 'The original MySQL session is still visible. The fence is held.',
                'login_unavailable' => 'The executor could not log in. Verify the original session stopped before using --confirm-stopped.',
                default => 'The drain check could not verify the session. The fence is held.',
            });

            return self::FAILURE;
        }

        $released = DB::transaction(function () use ($id, $store, $drain): bool {
            if (DB::connection()->getDriverName() === 'sqlite') {
                DB::table('operations')->whereRaw('0')->update(['id' => DB::raw('id')]);
            }
            $operation = Operation::query()->lockForUpdate()->whereKey($id)->first();
            $state = $operation->state ?? [];
            $engine = $state['engine'] ?? null;
            if ($operation === null || $operation->kind !== 'database.write' || $operation->lock_key === null
                || $operation->status !== OperationStatus::Failed || $operation->error_code !== 'database.write_outcome_unknown'
                || ($operation->input['driver'] ?? null) !== 'mysql' || ! is_array($engine) || ($engine['hold_resource'] ?? false) !== true) {
                return false;
            }
            $state['engine'] = [...$engine, 'hold_resource' => false, 'write_fence_released_at' => now()->toISOString()];
            $store->change($operation, ['lock_key' => null, 'state' => $state]);
            Activity::query()->create([
                'log_name' => 'commands', 'event' => 'command', 'description' => 'Released a MySQL write fence',
                'command' => 'database:release-write-fence', 'request_id' => (string) Str::uuid(), 'status' => 'succeeded',
                'subject_type' => Operation::class, 'subject_id' => $operation->id,
                'properties' => ['operation_id' => $operation->id, 'operator' => self::operator(), 'drain' => $drain],
            ]);

            return true;
        });
        if (! $released) {
            $this->error('The Operation has no failed MySQL write fence to release.');

            return self::FAILURE;
        }

        $this->info("Released the MySQL write fence on Operation {$id}.");

        return self::SUCCESS;
    }

    private static function operator(): string
    {
        $uid = posix_geteuid();
        $account = posix_getpwuid($uid);
        $effective = $account === false ? "uid:{$uid}" : $account['name'];
        $sudo = getenv('SUDO_USER');

        return is_string($sudo) && preg_match('/\A[a-zA-Z0-9_.-]{1,128}\z/D', $sudo) === 1
            ? "{$sudo} via {$effective}" : $effective;
    }
}
