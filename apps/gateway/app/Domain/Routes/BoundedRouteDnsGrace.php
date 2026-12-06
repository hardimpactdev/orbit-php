<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\AppDev\PrivateDnsAnswerExpiry;
use App\Infrastructure\Processes\CommandDeadline;
use Carbon\CarbonInterface;

final readonly class BoundedRouteDnsGrace
{
    public function __construct(private PrivateDnsAnswerExpiry $expiry, private CommandDeadline $deadline) {}

    public function waitAfter(?CarbonInterface ...$movedAt): void
    {
        $remaining = 0;
        foreach ($movedAt as $moved) {
            $remaining = max($remaining, $this->expiry->remainingAfter($moved));
        }

        if ($remaining > 0 && $this->deadline->cap((float) $remaining) < $remaining) {
            throw $this->deadline->exceeded();
        }

        $this->expiry->waitAfter(...$movedAt);
    }
}
