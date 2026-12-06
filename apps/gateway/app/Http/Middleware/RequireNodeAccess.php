<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Schedules\ScheduleRunAuthority;
use App\Http\Authorization\ActiveGatewayMissing;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Authorization\ServingNodeResolver;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Schedule;
use Closure;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use ReflectionClass;
use ReflectionMethod;
use Symfony\Component\HttpFoundation\Response;

final readonly class RequireNodeAccess
{
    public const string ScopedScheduleRun = 'orbit.scoped_schedule_run';

    public function __construct(
        private NodeAccessAuthorizer $authorizer,
        private ServingNodeResolver $resolver,
    ) {}

    /**
     * @param  Closure(Request): Response  $next
     */
    public function handle(Request $request, Closure $next): Response
    {
        $scope = $this->scope($request);

        if (! $scope instanceof ServingNode) {
            $request->attributes->set('orbit.error_code', 'node_access.scope_missing');

            return $this->scopeMissing();
        }

        $consumer = $request->user();

        if (! $consumer instanceof Node) {
            $request->attributes->set('orbit.error_code', 'node_access.scope_missing');

            return $this->scopeMissing();
        }

        if ($scope === ServingNode::ProcessCollection) {
            $scope = $request->input('target_type') === null && $request->input('target_id') === null
                ? ServingNode::Collection
                : ServingNode::ProcessOwning;
        }

        if ($scope === ServingNode::Collection) {
            if ($this->authorizer->hasAnyAccess($consumer)) {
                return $next($request);
            }

            $request->attributes->set('orbit.error_code', 'node_access.required');

            return $this->required($consumer, null);
        }

        try {
            $servingNodes = $this->resolver->resolve($request, $scope);
        } catch (ActiveGatewayMissing) {
            $request->attributes->set('orbit.error_code', 'node_access.required');

            return $this->required($consumer, null);
        }

        if ($servingNodes === []) {
            return $next($request);
        }

        if (
            in_array($scope, [ServingNode::ScheduleHost, ServingNode::InstanceHost], true)
            && count($servingNodes) === 1
            && $this->sameNode($consumer, $servingNodes[0])
        ) {
            return $next($request);
        }

        if (in_array($scope, [ServingNode::CandidateClone, ServingNode::InstanceTransfer, ServingNode::InstanceCreation], true)
            || ($scope === ServingNode::RouteOwning && $this->isPublicProcessRoute($request))) {
            foreach ($servingNodes as $servingNode) {
                if (! $this->authorizer->allows($consumer, $servingNode)) {
                    $request->attributes->set('orbit.error_code', 'node_access.required');

                    return $this->required($consumer, $servingNode);
                }
            }

            return $next($request);
        }

        foreach ($servingNodes as $servingNode) {
            if ($this->authorizer->allows($consumer, $servingNode)) {
                return $next($request);
            }
        }

        if ($scope === ServingNode::ScheduleOwning && $this->allowsScheduleRun($request, $consumer)) {
            $request->attributes->set(self::ScopedScheduleRun, true);

            return $next($request);
        }

        $request->attributes->set('orbit.error_code', 'node_access.required');

        return $this->required($consumer, $servingNodes[0]);
    }

    private function allowsScheduleRun(Request $request, Node $consumer): bool
    {
        if (! $request->routeIs('schedule:run')) {
            return false;
        }

        $schedule = $request->route('schedule');
        if (! $schedule instanceof Schedule) {
            return false;
        }

        $instance = Instance::isMorphType($schedule->target_type) ? Instance::query()->find($schedule->target_id) : null;

        return ScheduleRunAuthority::allows($schedule, $consumer, $instance);
    }

    private function isPublicProcessRoute(Request $request): bool
    {
        if ($request->attributes->has('orbit.route_public_process')) {
            return $request->attributes->getBoolean('orbit.route_public_process');
        }
        $route = $request->route('route');

        return $route instanceof \App\Models\Route
            ? $route->isCustomProxy() && $route->cluster_id !== null
            : $request->input('publication') === 'public' && $request->input('process_id') !== null;
    }

    private function sameNode(Node $consumer, Node $serving): bool
    {
        return $consumer->getKey() === $serving->getKey();
    }

    private function scope(Request $request): ?ServingNode
    {
        $route = $request->route();

        if (! $route instanceof Route) {
            return null;
        }

        $controller = $route->getController();

        if (! is_object($controller)) {
            return null;
        }

        $method = new ReflectionMethod($controller, $route->getActionMethod());
        $methodAttribute = $method->getAttributes(RequiresNodeAccess::class)[0] ?? null;

        if ($methodAttribute !== null) {
            return $methodAttribute->newInstance()->servingNode;
        }

        $class = new ReflectionClass($controller);
        $classAttribute = $class->getAttributes(RequiresNodeAccess::class)[0] ?? null;

        return $classAttribute?->newInstance()->servingNode;
    }

    private function required(Node $consumer, ?Node $serving): JsonResponse
    {
        return response()->json([
            'error' => [
                'code' => 'node_access.required',
                'message' => 'Node access is required.',
                'details' => [
                    'consumer_node' => ['id' => $consumer->id, 'name' => $consumer->name],
                    'serving_node' => $serving instanceof Node
                        ? ['id' => $serving->id, 'name' => $serving->name]
                        : null,
                ],
            ],
        ], 403);
    }

    private function scopeMissing(): JsonResponse
    {
        return response()->json([
            'error' => [
                'code' => 'node_access.scope_missing',
                'message' => 'Node access scope is missing.',
                'details' => [],
            ],
        ], 500);
    }
}
