<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Nodes\NodeRoleRemovalPlanner;
use App\Models\Node;

/** A role removal plan without Node reads: one read of the departing Node, as the engine would run it. */
final class FakeRoleRemovalPlanner implements NodeRoleRemovalPlanner
{
    /** @var list<array{intent: array<string,mixed>, purge: bool}> */
    public array $planned = [];

    public function __construct(public bool $available = true) {}

    public function engineAvailable(): bool
    {
        return $this->available;
    }

    public function plan(Node $node, array $intent, bool $purge, bool $offline = false, bool $confirm = true): array
    {
        $this->planned[] = ['intent' => $intent, 'purge' => $purge];

        return ['steps' => ['confirm-node' => ['node' => $node->id, 'action' => 'ufw.rule.list', 'input' => ['comment_prefix' => 'orbit-role-remove']]],
            'participants' => [$node->id]];
    }
}
