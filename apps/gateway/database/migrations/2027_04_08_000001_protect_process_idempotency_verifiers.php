<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::table('operations', static function (Blueprint $table): void {
            $table->text('idempotency_secret_verifier')->nullable();
        });

        DB::table('operations')->whereIn('kind', ['process.create', 'process.update'])
            ->whereNotNull('idempotency_fingerprint')
            ->select(['id', 'idempotency_fingerprint'])
            ->eachById(static function (object $operation): void {
                DB::table('operations')->where('id', $operation->id)->update([
                    'idempotency_fingerprint' => null,
                    'idempotency_secret_verifier' => Crypt::encryptString($operation->idempotency_fingerprint),
                ]);
            });
    }

    public function down(): void
    {
        DB::table('operations')->whereNotNull('idempotency_secret_verifier')
            ->select(['id', 'idempotency_secret_verifier'])
            ->eachById(static function (object $operation): void {
                DB::table('operations')->where('id', $operation->id)->update([
                    'idempotency_fingerprint' => Crypt::decryptString($operation->idempotency_secret_verifier),
                ]);
            });

        Schema::table('operations', static function (Blueprint $table): void {
            $table->dropColumn('idempotency_secret_verifier');
        });
    }
};
