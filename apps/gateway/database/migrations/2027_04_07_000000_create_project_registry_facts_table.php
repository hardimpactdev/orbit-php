<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        // Registry and advisory facts per package, shared by every Project's dependency inspection and reused for a day
        // (docs/reference/projects.md#dependency-inspection). The Rust worker reads and writes it; no Project owns a row.
        Schema::create('project_registry_facts', function (Blueprint $table): void {
            $table->id();
            $table->string('ecosystem', 16);
            $table->string('name', 512);
            $table->json('facts');
            $table->dateTime('fetched_at');
            $table->timestamps();
            $table->unique(['ecosystem', 'name']);
        });
    }

    public function down(): void
    {
        Schema::dropIfExists('project_registry_facts');
    }
};
