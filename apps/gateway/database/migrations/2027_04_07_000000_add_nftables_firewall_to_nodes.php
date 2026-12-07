<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * Phase 1 firewall on nftables (docs/reference/firewall-nftables.md): a Node's backend (`ufw` until `firewall:migrate`
 * moves it to `nft`), the generation and content hash of the last policy the Gateway computed for it, and the origin of a
 * firewall rule that the migration adopted from ufw.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('nodes', function (Blueprint $table): void {
            $table->string('firewall_backend')->default('ufw');
            $table->unsignedBigInteger('firewall_generation')->default(0);
            $table->string('firewall_policy_sha')->nullable();
        });
        Schema::table('firewall_rules', function (Blueprint $table): void {
            $table->string('origin')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('firewall_rules', function (Blueprint $table): void {
            $table->dropColumn('origin');
        });
        Schema::table('nodes', function (Blueprint $table): void {
            $table->dropColumn(['firewall_backend', 'firewall_generation', 'firewall_policy_sha']);
        });
    }
};
