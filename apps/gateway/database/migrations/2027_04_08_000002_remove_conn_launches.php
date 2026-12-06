<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    private const array LaunchKinds = ['conn.launch', 'conn.launch_dispatch', 'conn.launch_inspect'];

    public function up(): void
    {
        DB::transaction(function (): void {
            // Terminalize only retired kinds and work owned by a launch. A shared wake still serves its other callers.
            $now = now();
            Operation::query()->whereIn('status', OperationStatus::openValues())
                ->whereRaw(<<<'SQL'
                    (kind IN ('conn.launch','conn.launch_dispatch','conn.launch_inspect') OR
                     (kind IN ('instance.create','instance.wake','instance.start','instance.complete','instance.sleep','instance.destroy')
                      AND coalesce(json_extract(state, '$.wake_shared'), 0) <> 1
                      AND EXISTS (
                        SELECT 1 FROM operations AS parent WHERE parent.kind = 'conn.launch' AND (
                            parent.id = operations.parent_operation_id
                            OR parent.id = json_extract(operations.state, '$.conn_launch_owner')
                            OR (operations.kind = 'instance.create' AND parent.id = json_extract(operations.input, '$.conn_launch_operation_id'))
                        )
                      )))
                    SQL)
                ->eachById(static function (Operation $operation) use ($now): void {
                    $operation->forceFill([
                        'status' => OperationStatus::Failed,
                        'failed_step' => $operation->current_step,
                        'current_step' => null,
                        'error_code' => 'conn.launch_removed',
                        'finished_at' => $now,
                        'lock_key' => null,
                        'sequence' => $operation->sequence + 1,
                    ])->save();
                    DB::table('route_publication_holds')->where('operation_id', $operation->id)->delete();
                    DB::table('route_withdrawal_holds')->where('operation_id', $operation->id)->delete();
                    DB::table('operation_engine_steps')->where('operation_id', $operation->id)
                        ->whereIn('status', ['pending', 'sent'])->update([
                            'status' => 'skipped', 'resend_at_ms' => null, 'done_ms' => $now->getTimestampMs(),
                            'error_code' => 'conn.launch_removed', 'updated_at' => $now,
                        ]);
                });

            DB::table('operation_version_dependencies')->whereIn('kind', self::LaunchKinds)
                ->orWhereIn('child_kind', self::LaunchKinds)->delete();
            DB::unprepared('DROP TRIGGER IF EXISTS operations_version_launch_retry');
            DB::unprepared('DROP TRIGGER IF EXISTS operations_version_admission');
            (require __DIR__.'/2027_03_08_000004_pin_operation_versions.php')->installAdmissionFence();
            Schema::dropIfExists('conn_launch_intents');
            if (Schema::hasColumn('executor_wake_notices', 'reconcile_conn')) {
                Schema::table('executor_wake_notices', static fn (Blueprint $table) => $table->dropColumn('reconcile_conn'));
            }
        });
    }

    public function down(): void
    {
        DB::transaction(function (): void {
            (require __DIR__.'/2027_03_07_000000_create_conn_launch_intents_table.php')->up();
            (require __DIR__.'/2027_03_08_000005_fence_conn_launch_retries.php')->up();
            Schema::table('executor_wake_notices', static fn (Blueprint $table) => $table->boolean('reconcile_conn')->default(false));
        });
    }
};
