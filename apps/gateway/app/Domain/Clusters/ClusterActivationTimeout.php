<?php

declare(strict_types=1);

namespace App\Domain\Clusters;

use App\Domain\Shared\ResourceOperationException;
use Throwable;

final class ClusterActivationTimeout extends ResourceOperationException
{
    // Keep two seconds of the 55-second request budget to send the response.
    public const float ForwardSeconds = 45.0;

    public const float CleanupSeconds = 8.0;

    public function __construct(Throwable $previous)
    {
        parent::__construct(
            'cluster.activation_timeout',
            'Cluster activation reached its request deadline. Retry the same activation to finish convergence.',
            504,
            $previous,
        );
    }
}
