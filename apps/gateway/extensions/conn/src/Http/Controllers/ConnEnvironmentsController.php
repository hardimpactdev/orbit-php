<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Data\Operations\OperationData;
use App\Domain\Nodes\PrimaryAgentNode;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Validation\ValidationException;
use Orbit\Extensions\Conn\Actions\AdmitConnRenewalAction;
use Orbit\Extensions\Conn\Actions\RegisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Actions\UnregisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Data\ConnEnvironmentData;
use Orbit\Extensions\Conn\Domain\ConnReservations;
use Orbit\Extensions\Conn\Domain\ConnServerAccess;
use Orbit\Extensions\Conn\Http\Requests\RegisterConnEnvironmentRequest;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

final class ConnEnvironmentsController extends Controller
{
    #[RequiresNodeAccess(ServingNode::Collection)]
    public function index(Request $request, ConnServerAccess $access, PrimaryAgentNode $primaryAgent): JsonResponse
    {
        $caller = $request->user();
        assert($caller instanceof Node, description: 'Authenticated peer must be a Node.');

        $environments = $access->visible($caller, ConnEnvironment::query())
            ->with(['node.roles', 'instance.runtime', 'instance.project', 'instance.node', 'instance.routes'])
            ->orderBy('label')
            ->orderBy('id')
            ->get();
        // A reserved clone's server names its reservation until the finalize (/reference/conn#reserve-a-clone): one read for the list.
        $reservations = ConnReservations::open(array_values($environments->pluck('instance_id')->filter()->all()));
        $primaryAgentNodeId = $primaryAgent->resolveId();

        return response()->json([
            'data' => $environments
                ->map(static fn (ConnEnvironment $environment): array => ConnEnvironmentData::fromModel(
                    $environment,
                    $environment->instance_id === null ? null : ($reservations[$environment->instance_id] ?? null),
                    $primaryAgentNodeId,
                )->toArray())
                ->values()
                ->all(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }

    /** The same admission as the hourly sweep, at once and past its wait for a stopped container; it refuses while one runs. */
    #[RequiresNodeAccess(ServingNode::Collection)]
    #[StartsOperation('conn.environment_renew', bindCaller: true)]
    public function renew(Request $request, ConnEnvironment $environment, ConnServerAccess $access, AdmitConnRenewalAction $action): JsonResponse
    {
        $caller = $request->user();
        assert($caller instanceof Node);
        $access->assert($caller, $environment);

        $content = $request->getContent();
        if ($request->isJson() && trim($content) !== '' && ! json_validate($content)) {
            throw ValidationException::withMessages(['body' => ['The request body must be a valid JSON object.']]);
        }

        return response()->json(['data' => OperationData::fromModel($action->execute($environment, $caller))->toArray(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')]], 202);
    }

    public function store(RegisterConnEnvironmentRequest $request, RegisterConnEnvironmentAction $action, PrimaryAgentNode $primaryAgent): JsonResponse
    {
        $node = $request->user();
        assert($node instanceof Node, description: 'Authenticated peer must be a Node.');

        return response()->json([
            'data' => ConnEnvironmentData::fromModel($action->execute($node, $request->payload()), primaryAgentNodeId: $primaryAgent->resolveId())->toArray(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }

    #[RequiresNodeAccess(ServingNode::Collection)]
    public function destroy(Request $request, string $environment, UnregisterConnEnvironmentAction $action): JsonResponse
    {
        $caller = $request->user();
        assert($caller instanceof Node, description: 'Authenticated peer must be a Node.');

        return response()->json([
            'data' => [
                'environment_id' => $environment,
                'removed' => $action->execute($caller, $environment),
            ],
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }
}
