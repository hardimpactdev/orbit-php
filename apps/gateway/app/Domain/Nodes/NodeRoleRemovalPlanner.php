<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;

/** Builds the executor plan of one role removal; RustNodeRoleRemoval is the product binding. */
interface NodeRoleRemovalPlanner
{
    /** Whether the engine runs role removal at all, before any Node is read. */
    public function engineAvailable(): bool;

    /**
     * @param  array<string,mixed>  $intent  NativeNodeRoleRemovalInput::capture
     * @return array{steps: array<string,array<string,mixed>>, participants: list<int>}
     *
     * @throws ResourceOperationException
     */
    public function plan(Node $node, array $intent, bool $purge, bool $offline = false, bool $confirm = true): array;
}
