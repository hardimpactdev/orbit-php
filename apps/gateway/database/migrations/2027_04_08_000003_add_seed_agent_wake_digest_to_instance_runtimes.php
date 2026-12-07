<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The rendered agent-instructions digest (RefreshDefaultAgentInstructions::digest) that a sleeping default's last
 * `agent-instructions` wake attempted, so a failed wake does not retry every minute until the default recovers or the
 * instructions change.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->string('seed_agent_wake_digest', 64)->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->dropColumn('seed_agent_wake_digest');
        });
    }
};
