<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Operations\DirectReceiptContribution;
use Orbit\Extensions\Conn\Actions\AdmitConnCleanupAction;
use Orbit\Extensions\Conn\Actions\AdmitConnRenewalAction;

/** Conn kinds that run only on the executor, as one Rust receipt plan, and the projections that settle their receipts. */
final readonly class ConnReceiptProjections implements DirectReceiptContribution
{
    public function receiptProjections(): array
    {
        // The renewal of a container server's Gateway session (docs/reference/conn.md#renewal-of-an-instance-server).
        return [AdmitConnRenewalAction::Kind => ConnRenewalProjection::class, AdmitConnCleanupAction::Kind => ConnCleanupProjection::class];
    }
}
