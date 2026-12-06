<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Operations\DirectReceiptContribution;

final readonly class MetricsReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        return [
            'metrics.exporter_enable' => MetricsExporterOperationProjection::class,
            'metrics.exporter_disable' => MetricsExporterOperationProjection::class,
        ];
    }
}
