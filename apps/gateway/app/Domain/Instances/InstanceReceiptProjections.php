<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Operations\DirectReceiptContribution;

final readonly class InstanceReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        return [RustInstanceUnregister::Kind => InstanceUnregisterProjection::class];
    }
}
