<?php

declare(strict_types=1);

/*
 * The proof Project and its copies' memory, read by the seed and CI-places layer (App\Domain\Proof\ProofSettings). The Gateway runs no
 * proof since ADR 0277 (a proof is `swamp/proof/runner/runner.py job`); this layer goes in a later removal.
 */
return [
    // The Project whose default seeds the proof copies on each CI Node: the nested-fleet Project of the Orbit container.
    'project' => 78,
    // One copy's peak memory in bytes, with room above the measured peak. A copy goes on a Node only when the Node's MemAvailable holds it.
    'copy_memory' => 8 * 1024 ** 3,
];
