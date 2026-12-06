<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    private const string CommitRequirement = 'OR (NEW.starting_commit IS NULL AND NOT (NEW.runtime_published = 0 AND EXISTS';

    public function up(): void
    {
        if (DB::getDriverName() !== 'sqlite') {
            return;
        }

        DB::transaction(static function (): void {
            Schema::table('instance_removals', function (Blueprint $table): void {
                $table->json('unregister_progress')->nullable();
            });
            $trigger = DB::selectOne("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'instance_removal_members_insert'");
            $sql = is_object($trigger) && is_string($trigger->sql ?? null) ? $trigger->sql : null;
            if ($sql === null || substr_count($sql, self::CommitRequirement) !== 1) {
                throw new LogicException('The Instance removal member trigger changed before the unregister migration.');
            }

            // Keep the original destroy and failed-create guards. A verified unregister keeps its source and has one member.
            $verified = <<<'SQL'
                OR (NEW.starting_commit IS NULL AND NOT (
                    NEW.source_commit IS ''
                    AND NEW.runtime_published IS 1
                    AND NEW.source_layout = 'checkout'
                    AND NEW.route_id IS NULL
                    AND json_array_length(NEW.route_ids) = 0
                    AND EXISTS (
                        SELECT 1 FROM instance_removals AS removal
                        WHERE removal.id = NEW.instance_removal_id
                            AND removal.kind = 'unregister'
                            AND removal.total = 1
                            AND removal.requested_instance_id = NEW.instance_id
                            AND json_extract(removal.native_intent, '$.rust_unregister.binding.instance') = NEW.instance_id
                            AND json_extract(removal.native_intent, '$.rust_unregister.binding.node') = NEW.node_id
                            AND json_extract(removal.native_intent, '$.rust_unregister.binding.removal') = removal.id
                            AND json_extract(removal.native_intent, '$.rust_unregister.binding.source_digest') = removal.inventory_digest
                            AND json_extract(removal.native_intent, '$.rust_unregister.binding.commitless_checkout') = NEW.checkout_path
                            AND length(json_extract(removal.native_intent, '$.rust_unregister.digest')) = 64
                    )
                ) AND NOT (NEW.runtime_published = 0 AND EXISTS
                SQL;

            DB::unprepared('DROP TRIGGER instance_removal_members_insert');
            DB::statement(str_replace(self::CommitRequirement, $verified, $sql));
        });
    }

    public function down(): void
    {
        throw new LogicException('A verified checkout removal may already be running without a recorded starting commit.');
    }
};
