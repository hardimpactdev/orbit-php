<?php

declare(strict_types=1);

namespace App\Domain\Clusters;

use App\Domain\Shared\ResourceOperationException;
use Throwable;

final class ClusterActivationTimeout extends ResourceOperationException
{
    // The last two seconds are for the terminal Activity write and sending the response.
    public const float ForwardSeconds = 45.0;

    public const float CleanupSeconds = 8.0;

    public const float ActivitySeconds = 1.0;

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
