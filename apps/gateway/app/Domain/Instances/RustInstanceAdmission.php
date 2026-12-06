<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Throwable;

/** Binds worker ownership within stock Instance admission, before the queued intent can dispatch. */
final readonly class RustInstanceAdmission
{
    public const string CompletePlan = 'instance.complete.r5';

    private const string Selected = 'orbit.instance_rust_admission';

    public static function select(Request $request, Route $route): void
    {
        if (! $route->named('instance:setup', 'instance:sleep', 'instance:wake', 'instance:complete', 'instance:unregister', 'instance:register', 'instance:restore', 'instance:clone', 'instance:create', 'instance:transfer', 'instance:migrate')) {
            return;
        }
        if (! $route->named('instance:complete') || app(RustEngineWorker::class)->supportsLocalPlan(self::CompletePlan)) {
            $request->attributes->set(self::Selected, $route->getName());
        }
    }

    public static function selected(string $route): bool
    {
        return request()->attributes->get(self::Selected) === $route;
    }

    /** @param array<string, mixed> $input */
    public function power(string $action, Instance $instance, InstanceRuntime $runtime, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        if (! self::selected('instance:'.$action) || $runtime->incus_project !== 'orbit-instances'
            || $runtime->container_name !== 'instance-'.$instance->id || ! ($input['route'] ?? $instance->routes()->where('sites_published', true)->exists())
            || ($action === 'wake' && (! is_array(data_get($input, 'container.web_config'))
                || ExecutorPowerIntent::frozenSleep($instance, $runtime) === null))) {
            return null;
        }
        $binding = ['schema' => 1, 'operation_version' => 1, 'node_id' => $instance->node_id,
            'instance_id' => $instance->id, 'runtime_id' => $runtime->id, 'project' => $runtime->incus_project,
            'container' => $runtime->container_name, 'marker' => $input['marker'], 't3_server' => $runtime->t3_port !== null];
        $socket = RustGatewayRouting::socket('instance');
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(3)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders(['X-Orbit-Ingress-Peer' => request()->server->getString('REMOTE_ADDR')])
                ->acceptJson()->post('http://127.0.0.1/api/v1/private/instance-power/'.$action.'/admit', $binding);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        if ($reply->status() === 412) {
            return null;
        }
        if ($reply->status() !== 204) {
            throw self::unavailable();
        }
        $operation = app(StartOperationAction::class)->execute('instance.'.$action, 'instance', $instance->id, $instance->node_id,
            [...$input, 'route' => true, 'signed_power' => true, 'rust_'.$action => $binding], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        if ($operation->wasRecentlyCreated) {
            OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $action, 'node_id' => $instance->node_id,
                'action' => $action, 'target' => (string) $instance->id, 'after' => [], 'status' => 'pending', 'sends' => 0,
                'budget_ms' => $action === 'wake' ? 36_000 : 90_000, 'resend_ms' => 1000, 'on_failure' => false, 'optional' => false]);
            $this->bind($operation, [], wakeBoot: $action === 'wake');
        }

        return $operation;
    }

    public static function ownsComplete(Operation $operation): bool
    {
        return $operation->kind === 'instance.complete' && $operation->operation_version === 1
            && $operation->target_type === 'instance' && $operation->parent_operation_id === null
            && $operation->triggered_by === 'node:'.$operation->node_id
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id)
            && data_get($operation->state, 'engine.owner') === 'rust'
            && data_get($operation->state, 'engine.instance_plan') === self::CompletePlan;
    }

    public static function completeUnclaimed(Operation $operation): bool
    {
        return self::ownsComplete($operation) && $operation->started_at === null
            && data_get($operation->state, 'engine.start_pending') === true
            && data_get($operation->state, 'engine.started_ms') === null;
    }

    /** @param array<string, mixed> $input */
    public function complete(Instance $instance, InstanceRuntime $runtime, Operation $create, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        if (! self::selected('instance:complete') || $caller !== 'node:'.$instance->node_id || $instance->name === 'default'
            || $instance->task_workspace_owner_id !== null || isset($create->state['conn_launch_owner'])
            || $runtime->incus_project !== 'orbit-instances' || $runtime->power_state !== InstanceRuntimePowerState::Running
            || $runtime->fleet_start_pending || InstanceFleetOperation::open($instance->id)
            || ($create->result['fleet_start'] ?? null) === 'background'
            || $create->node_id !== $instance->node_id
            || $input['route_id'] !== null || $instance->routes()->exists() || ! $instance->placedOnAppDev()) {
            return null;
        }
        $draft = (new Operation)->forceFill(['kind' => 'instance.complete', 'target_type' => 'instance',
            'target_id' => $instance->id, 'node_id' => $instance->node_id, 'input' => $input]);
        if (! app(EngineKinds::class)->routes($draft)) {
            return null;
        }
        $operation = app(StartOperationAction::class)->execute('instance.complete', 'instance', $instance->id, $instance->node_id, $draft->input,
            $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->bind($operation, ['instance_plan' => self::CompletePlan]);

        return $operation;
    }

    /** @param array<string, mixed> $input */
    public function register(Instance $instance, array $input, ?string $requestId): ?Operation
    {
        if (! self::selected('instance:register') || ($input['protect_environment'] ?? null) !== true
            || ($input['run_setup'] ?? null) !== false || ($input['setup'] ?? null) !== null
            || ($input['members'] ?? null) !== [] || ($input['route_id'] ?? null) !== null
            || ! is_string($input['application'] ?? null)
            || preg_match('#^/(?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+$#D', $input['application']) !== 1
            || array_intersect(['.', '..'], explode('/', $input['application'])) !== []) {
            return null;
        }
        $bus = app(EngineBus::class);
        if (! in_array('file.ensure_metadata', $bus->nodeFeatures($instance->node_id), true)
            || ! in_array('file.ensure', $bus->nodeActions($instance->node_id), true)
            || ! in_array('file.ensure', $bus->nodeTargetActions($instance->node_id), true)) {
            return null;
        }
        $operation = app(StartOperationAction::class)->execute('instance.register', 'instance', $instance->id, $instance->node_id,
            $input, 'operator', $requestId, start: false);
        $this->bind($operation, ['instance_plan' => 'instance.register.protect_environment']);

        return $operation;
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.gateway_unavailable', 'The Gateway could not reach the handler for this family.', 503);
    }

    /** @param array<string, mixed> $plan */
    public function bind(Operation $operation, array $plan, bool $wakeBoot = false): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }

        if (config()->string('orbit.rust_engine_socket') === '') {
            throw self::unavailable();
        }
        $now = now()->getTimestampMs();
        $engine = ['owner' => 'rust', 'admitted_ms' => $now, 'start_pending' => true, ...$plan];
        $state = [...($operation->state ?? []), 'swamp_run_id' => EngineRun::runIdOf($operation->id)];
        if ($wakeBoot) {
            $state['executor_native_swamp_start'] = $state['swamp_start'];
        }
        unset($state['swamp_start']);
        $state['engine'] = $engine;
        $operation->state = $state;
        $seconds = OperationRunBudgets::seconds($operation);
        $state['engine'] = [...$engine, 'budget_seconds' => $seconds, 'deadline_ms' => $now + 1000 * $seconds];
        if (self::ownsComplete($operation)) {
            $state['engine']['deadline_ms'] = OperationRunBudgets::deadline($operation)?->getTimestampMs();
            $state['engine']['budget_seconds'] = OperationBudgetTable::SecondsByKind[$operation->kind];
        }
        app(OperationStore::class)->change($operation, ['state' => $state]);
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                // The reconciler nudge retries the start using the same Operation identity.
                report($exception);
            }
        });
    }
}
