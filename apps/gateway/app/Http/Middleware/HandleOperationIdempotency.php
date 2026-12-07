<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Data\Operations\OperationData;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\TaskPullRequestMergeQueueReconciler;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Task;
use Closure;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Validation\ValidationException;
use Symfony\Component\HttpFoundation\Response;

/** Checks a start key after access checks, before Form Requests or target creation. */
final readonly class HandleOperationIdempotency
{
    public function __construct(private OperationIdempotency $idempotency) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $route = $request->route();

        if (! $route instanceof Route) {
            return $next($request);
        }

        if ($request->routeIs('task:cancel') && $request->route('task') instanceof Task && $request->route('task')->parent_id !== null) {
            return $next($request);
        }

        $start = StartsOperation::forRoute($route);
        if ($start === null || ! $start->keyed) {
            return $next($request);
        }
        $kind = $start->requestKind($request);
        OperationKinds::executor($kind);
        $identity = self::identity($request, $route, $start);
        if ($identity === null) {
            return $next($request);
        }

        $caller = $request->user();
        $secretVerifier = $start->compareSecretInputs ? app(OperationRequestFingerprint::class)->secretVerifier(
            $caller instanceof Node ? $caller : null, $route->getName(), $route->parameters(), $request->getContent(), $start,
        ) : null;

        return $this->idempotency->under($kind, $identity['key'], $identity['fingerprint'], function () use ($kind, $next, $request): Response {
            $operation = $this->idempotency->replay($kind);
            if ($operation !== null && $operation->kind === OperationKinds::TasksPrMerge) {
                $head = $request->input('head_sha');
                $expectedHead = is_string($head) ? $head : (is_string($operation->input['head_sha'] ?? null) ? $operation->input['head_sha'] : '');
                $operation = app(TaskPullRequestMergeQueueReconciler::class)->reconcileOperation($operation, $expectedHead);
            }

            return $operation === null ? $next($request) : $this->response($operation, $request);
        }, secretVerifier: $secretVerifier);
    }

    /** The deleted Node's access edge is gone. Only its original offline removal caller can replay the saved receipt. */
    public function replayRemovedNode(Request $request): Response
    {
        $route = $request->route();
        $caller = RequireActiveWireGuardPeer::activePeer($request);
        $selector = $request->route('node');
        $node = is_string($selector) && ctype_digit($selector)
            ? filter_var(ltrim($selector, '0'), FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]])
            : false;
        if (! $route instanceof Route || ! $caller instanceof Node || ! is_int($node)) {
            abort(404);
        }
        $start = StartsOperation::forRoute($route);
        abort_unless($start !== null && $start->kind === 'node.remove', 404);
        // The live model contributed its integer key to this fingerprint before deletion.
        $identity = self::identify($request, $route, $start, ['node' => $node]);
        abort_if($identity === null, 404);
        $owned = Operation::query()->where('kind', 'node.remove')->where('target_type', 'node')->where('target_id', $node)
            ->where('status', OperationStatus::Succeeded)->where('idempotency_key', $identity['key'])
            ->where('input->caller_node_id', $caller->id)->where('input->offline', true)->exists();
        abort_unless($owned, 404);

        return $this->idempotency->under($start->kind, $identity['key'], $identity['fingerprint'], function () use ($start, $request): Response {
            $operation = $this->idempotency->replay($start->kind);
            abort_if($operation === null, 404);

            return $this->response($operation, $request);
        });
    }

    private function response(Operation $operation, Request $request): JsonResponse
    {
        $callerName = $operation->callerNodeId() === null ? null : Node::query()->find($operation->callerNodeId())?->name;

        return response()->json([
            'data' => (in_array($operation->kind, ['tasks.cancel', 'node.add'], true)
                ? OperationData::summary($operation, $callerName)
                : OperationData::fromModel($operation, $callerName))->toArray(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ], 202);
    }

    /**
     * The public request determines the identity before either runtime owns admission or replay.
     *
     * @return array{key: string, fingerprint: string}|null
     */
    public static function identity(Request $request, Route $route, StartsOperation $start): ?array
    {
        return self::identify($request, $route, $start, $route->parameters());
    }

    /**
     * @param  array<string, mixed>  $parameters
     * @return array{key: string, fingerprint: string}|null
     */
    private static function identify(Request $request, Route $route, StartsOperation $start, array $parameters): ?array
    {
        if (! $request->headers->has('Idempotency-Key')) {
            if ($start->requiresKey) {
                throw ValidationException::withMessages(['Idempotency-Key' => ['Idempotency-Key is required.']]);
            }

            return null;
        }

        $keys = $request->headers->all('Idempotency-Key');
        $key = $keys[0] ?? '';
        if (count($keys) !== 1 || preg_match('/\A[A-Za-z0-9._:-]{1,128}\z/D', $key) !== 1) {
            throw ValidationException::withMessages(['Idempotency-Key' => ['The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.']]);
        }

        $caller = $request->user();

        return [
            'key' => $key,
            'fingerprint' => app(OperationRequestFingerprint::class)->make(
                $caller instanceof Node ? $caller : null, $route->getName(), $parameters, $request->getContent(), $start,
            ),
        ];
    }
}
