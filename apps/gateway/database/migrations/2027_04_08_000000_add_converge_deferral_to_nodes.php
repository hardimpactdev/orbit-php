<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The first time a converge deferred a T3 restart, and the containers still holding it
 * (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change). Cleared when a converge restarts them.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('nodes', function (Blueprint $table): void {
            $table->json('converge_deferral')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('nodes', function (Blueprint $table): void {
            $table->dropColumn('converge_deferral');
        });
    }
};
