<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\Operations\DirectReceiptContribution;

/** Instance environment kinds that run only as a Rust receipt plan on the executor, and the projections that settle them. */
final readonly class InstanceEnvironmentReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        return [
            'instance.env_import' => NativeInstanceEnvironmentImportProjection::class,
            DevelopmentMailUpdate::Kind => DevelopmentMailUpdate::class,
            RustInstanceEnvironmentSync::Kind => NativeInstanceEnvironmentProjection::class,
        ];
    }
}
