<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use Illuminate\Support\Facades\Config;

/**
 * The proof settings of `config/proof.php` that the seed and CI-places layer still reads. The Gateway runs no proof since ADR 0277;
 * that layer goes in a later removal.
 */
final readonly class ProofSettings
{
    public function projectId(): int
    {
        return Config::integer('proof.project');
    }

    /** One proof copy's peak memory in bytes: a Node takes a copy only while its available memory holds one more (ProofCopyHosts). */
    public function copyMemory(): int
    {
        return max(1, Config::integer('proof.copy_memory'));
    }
}
