<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Domain\Shared\ResourceOperationException;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Instance;

final class InstanceMailController extends Controller
{
    #[RequiresNodeAccess(ServingNode::InstanceOwning)]
    #[StartsOperation('instance.mail_update')]
    public function store(Instance $instance): never
    {
        throw new ResourceOperationException('instance.executor_unavailable', 'The Node cannot run mail update on its executor.', 409);
    }
}
