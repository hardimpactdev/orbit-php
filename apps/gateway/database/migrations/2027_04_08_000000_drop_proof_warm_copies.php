<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The warm proof copy pool goes with the Gateway's proof Operations (ADR 0277): a proof is the standalone `runner.py job`. Before the
 * release that runs this, the release steps end every open proof Operation, so no warm copy is waiting.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::dropIfExists('proof_warm_copies');
    }

    public function down(): void
    {
        Schema::create('proof_warm_copies', function (Blueprint $table): void {
            $table->id();
            $table->foreignId('task_id')->unique()->constrained('tasks')->cascadeOnDelete();
            $table->foreignId('node_id')->constrained('nodes')->cascadeOnDelete();
            $table->string('seed_commit');
            $table->timestamp('seed_taken_at');
            $table->timestamp('dropped_at')->nullable();
            $table->timestamps();
        });
    }
};
