<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Operations\DirectReceiptContribution;

/** Task kinds that run only on the executor, as one Rust receipt plan, and the projections that settle their receipts. */
final readonly class TaskReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        // The task check (docs/reference/tasks.md#the-check-on-the-executor): admission binds its plan or answers 409.
        return ['tasks.check' => TaskCheckProjection::class];
    }
}
