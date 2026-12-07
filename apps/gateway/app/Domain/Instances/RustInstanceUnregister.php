<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Instances\StartInstanceDestroyAction;
use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Schedules\NativeSchedules;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Admits checkout removal. The signed graph owns every host effect. */
final readonly class RustInstanceUnregister
{
    public const string Kind = 'instance.unregister';

    private const string Plan = 'instance.unregister.r1';

    private const string RoutePlan = 'instance.unregister.r2';

    public function __construct(
        private RustEngineWorker $worker,
        private RustReceiptPlan $receipts,
        private InstanceUnregisterCleanup $cleanup,
        private OperationIdempotency $idempotency,
        private StartOperationAction $operations,
        private DirectInstanceDestroyIntent $intent,
        private InstanceUnregisterRoutes $routes,
        private RoutePublicationHolds $holds,
    ) {}

    public function admit(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        $result = DB::transaction(function () use ($instance, $caller, $requestId): Operation|ResourceOperationException {
            if (DB::connection()->getDriverName() === 'sqlite') {
                // A zero-row write takes the reservation before looking at anything another admission could change.
                DB::table('instances')->where('id', 0)->update(['id' => 0]);
            }
            if (($replay = $this->idempotency->replay(self::Kind)) !== null) {
                return $replay;
            }
            $current = Instance::query()->lockForUpdate()->findOrFail($instance->id);
            if (! $current->placedOnAppDev()) {
                throw new ResourceOperationException('operation.kind_unavailable', 'Only a host checkout development Instance can be unregistered.', 503);
            }
            if ($current->runtime()->exists()) {
                throw new ResourceOperationException('instance.unregister_container', 'A container Instance must be destroyed.', 409);
            }
            $snapshot = app(StartInstanceDestroyAction::class)->snapshot($current, false, InstanceRemovalKind::Unregister);

            return $this->record($current, $snapshot, $caller, $requestId);
        });

        if ($result instanceof ResourceOperationException) {
            throw $result;
        }

        return $result;
    }

    /** @param array<string,mixed> $snapshot */
    private function record(Instance $instance, array $snapshot, ?string $caller, ?string $requestId): Operation|ResourceOperationException
    {
        $member = ValidatedData::object(data_get($snapshot, 'members.0'));
        $commitless = ($member['starting_commit'] ?? null) === null;
        if (($member['instance_id'] ?? null) !== $instance->id || ($member['node_id'] ?? null) !== $instance->node_id
            || ($member['run_teardown'] ?? null) !== false || ($member['source_layout'] ?? null) !== InstanceSourceLayout::Checkout->value
            || ! is_string($member['repository_identity'] ?? null) || $member['repository_identity'] === ''
            || ! is_string($member['checkout_path'] ?? null) || ! is_string($member['root'] ?? null)) {
            throw $commitless ? InstanceUnregisterCleanup::unverifiedCheckout() : InstanceUnregisterCleanup::conflict();
        }
        InstanceMigration::assertSettled($instance);
        StartInstanceDestroyAction::refuseWhileSyncHolds($instance);
        $lock = OperationStore::lockKey('instance', $instance->id);
        if (Operation::query()->where('lock_key', $lock)->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this checkout.', 409);
        }
        $processes = array_values(Process::query()->whereIn('owner_type', Instance::morphTypes())->where('owner_id', $instance->id)->orderBy('id')->get()->all());
        $schedules = array_values(Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)->orderBy('id')->get()->all());
        self::assertDependenciesFree($instance->id, $processes, $schedules);
        $inventory = $this->cleanup->inventory($instance, $processes, $schedules);
        $cron = [];
        foreach ($schedules as $schedule) {
            if ($schedule->trigger === ScheduleTrigger::Swamp) {
                if (RustScheduleCron::owns($schedule)) {
                    throw InstanceUnregisterCleanup::conflict();
                }
                $cron[$schedule->id] = $schedule->host_node_id;
            }
        }
        $checkout = ValidatedData::string($member['checkout_path']);
        $removalId = ValidatedData::string($snapshot['removal_id']);
        $removal = $instance->status === InstanceState::Removing ? InstanceRemoval::query()->lockForUpdate()->findOrFail($removalId) : null;
        $legacy = $removal !== null && ! isset($snapshot['rust_unregister']);
        $saved = self::savedManifest($removal);
        if ($legacy && $saved === null && $removal->status !== InstanceRemovalStatus::Failed) {
            throw InstanceUnregisterCleanup::conflict();
        }
        $first = $saved === null;
        $routeIds = array_values(array_filter([$member['route_id'] ?? null, ...ValidatedData::integerList($snapshot['additional_route_ids'])]));
        $routeIds = array_values(array_unique(ValidatedData::integerList($routeIds)));
        sort($routeIds);
        if (! $this->worker->supportsLocalPlan($routeIds === [] ? self::Plan : self::RoutePlan)) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $progress = ['complete' => [], 'cron_done' => [], ...($removal->unregister_progress ?? [])];
        $complete = ValidatedData::stringList($progress['complete']);
        $routePlan = $this->routes->plan($instance, $routeIds, $removalId, InstanceState::from(ValidatedData::string($member['stored_status'])), $complete, $first ? null : ValidatedData::object(data_get($saved, 'binding.routes', [])),
            $legacy, $removal?->route_withdrawn_at !== null);
        $binding = ['version' => $routeIds === [] ? 1 : 2, 'instance' => $instance->id, 'node' => $instance->node_id,
            'removal' => $removalId, 'source_digest' => $snapshot['inventory_digest'],
            'inventory' => $inventory, 'cron' => $cron, ...($commitless ? ['commitless_checkout' => $checkout] : []),
            ...($routeIds === [] ? [] : ['routes' => $routePlan['inventory']])];
        if ($saved !== null && ($saved['binding'] ?? null) !== $binding) {
            throw InstanceUnregisterCleanup::conflict();
        }
        $manifest = $saved ?? ['binding' => $binding, 'observed' => []];
        $pending = array_diff_key($inventory, array_fill_keys($complete, true));
        $nodes = array_values(array_unique([$instance->node_id, ...ValidatedData::integerList(array_column($pending, 'node'))]));
        if (Node::query()->whereKey($nodes)->where('platform', 'linux')->where('status', LifecycleStatus::Active)->count() !== count($nodes)) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $this->cleanup->assertAvailable($pending === [] ? ['hibernation' => $inventory['hibernation']] : $pending);
        if ($first && $commitless) {
            $this->cleanup->verifyCommitlessCheckout($instance->node_id, $checkout);
        }
        $steps = $routePlan['steps'];
        $groups = $routePlan['groups'];
        $observed = ValidatedData::object($manifest['observed']);
        if (! $first && ($manifest['digest'] ?? null) !== self::digest($binding, $observed)) {
            throw InstanceUnregisterCleanup::conflict();
        }
        foreach ($pending as $name => $item) {
            $original = $first ? null : ValidatedData::object($observed[$name] ?? null);
            $plan = $this->cleanup->observe($name, $item, $original);
            if ($first) {
                $observed[$name] = $plan['observed'];
            }
            $steps += $plan['steps'];
            $groups[$name] = array_key_last($plan['steps']);
        }
        $manifest['observed'] = $observed;
        $manifest['digest'] = self::digest($binding, $observed);
        $participants = array_values(array_unique([$instance->node_id, ...ValidatedData::integerList(array_column($inventory, 'node')), ...$routePlan['nodes']]));
        $runtime = [
            'processes' => array_map(static fn (Process $process): array => ['process_id' => $process->id], $processes),
            'schedules' => array_map(static fn (Schedule $schedule): array => ['id' => $schedule->id], $schedules),
        ];
        $input = $this->intent->record([...$snapshot, 'rust_unregister' => $manifest, 'unregister_runtime' => $runtime,
            'participant_node_ids' => $participants]);
        $input['route_engine_hold'] = ['publications' => array_map(static fn (int $id): array => ['node_id' => $id, 'serves_routes' => true], $routePlan['nodes'])];
        $removal = InstanceRemoval::query()->findOrFail(ValidatedData::string($input['removal_id']));
        if ($legacy && $first) {
            // The old native intent remains immutable. Persist the new binding beside completed groups.
            $progress['rust_manifest'] = $manifest;
            $removal->update(['unregister_progress' => $progress]);
        }
        // Leave the immutable binding and progress even if Swamp acknowledges only part of the cron cleanup.
        $schedulesById = collect($schedules)->keyBy('id');
        foreach (array_keys($cron) as $id) {
            if (in_array($id, ValidatedData::stringList($progress['cron_done']), true)) {
                continue;
            }
            try {
                $schedule = $schedulesById->get($id) ?? throw InstanceUnregisterCleanup::conflict();
                app(NativeSchedules::class)->remove($schedule);
            } catch (ResourceOperationException $error) {
                $removal->update(['status' => InstanceRemovalStatus::Failed, 'current_step' => InstanceRemovalStep::RuntimeCleanup,
                    'failed_step' => InstanceRemovalStep::RuntimeCleanup, 'error_code' => $error->errorCode]);

                return $error;
            }
            $progress['cron_done'] = [...ValidatedData::stringList($progress['cron_done']), $id];
            $removal->update(['unregister_progress' => $progress]);
        }
        if ($steps === []) {
            // A cancellation can arrive after the final receipt. The retry still has a signed completion check.
            $hibernation = ValidatedData::object($inventory['hibernation']);
            $path = ValidatedData::string(array_key_first(ValidatedData::object($hibernation['files'])));
            $steps['verify-absence'] = ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => ['state' => 'absent']];
        }
        $input['unregister_groups'] = $groups;
        $input['run_budget_seconds'] = max(120, count($steps) * 5 + array_sum(array_map(
            static fn (array $step): int => (int) ceil(ValidatedData::integer($step['budget_ms'] ?? 0) / 1000), $steps)));
        $operation = $this->operations->execute(self::Kind, 'instance', $instance->id, $instance->node_id,
            $input, $caller, $requestId, lockKey: $lock, start: false);
        $this->holds->holdUnregister($operation, $routePlan['nodes']);
        $this->receipts->bindAcrossNodes($operation, $steps, $participants);

        return $operation;
    }

    /** @param list<Process> $processes
     * @param  list<Schedule>  $schedules
     */
    private static function assertDependenciesFree(int $instance, array $processes, array $schedules): void
    {
        $ids = array_map(static fn (Process $process): int => $process->id, $processes);
        EngineTargetFence::processesFree($ids);
        foreach ($schedules as $schedule) {
            EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
        }
        if (Operation::query()->whereIn('status', OperationStatus::openValues())
            ->where(fn ($query) => $query->where('target_type', 'process')->whereIn('target_id', $ids)
                ->orWhere(fn ($schedule) => $schedule->where('target_type', 'instance_schedules')->where('target_id', $instance)
                    // A fire already in progress may finish. Unit cleanup waits on a direct timer invocation.
                    ->where('kind', '!=', 'schedule.run')))->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'A Process or Schedule operation holds this checkout.', 409);
        }
    }

    /** @param array<string,mixed> $binding
     * @param  array<string,mixed>  $observed
     */
    private static function digest(array $binding, array $observed): string
    {
        return hash('sha256', json_encode([$binding, $observed], JSON_THROW_ON_ERROR));
    }

    /** @return array<string,mixed>|null */
    public static function savedManifest(?InstanceRemoval $removal): ?array
    {
        $manifest = $removal?->native_intent['rust_unregister'] ?? $removal?->unregister_progress['rust_manifest'] ?? null;

        return $manifest === null ? null : ValidatedData::object($manifest);
    }

    public static function ownsInstance(int $instance): bool
    {
        return InstanceRemoval::query()->where('requested_instance_id', $instance)->where('kind', InstanceRemovalKind::Unregister)
            ->whereIn('status', [InstanceRemovalStatus::Removing, InstanceRemovalStatus::Failed])
            ->where(static fn ($query) => $query->whereNotNull('native_intent->rust_unregister')
                ->orWhereNotNull('unregister_progress->rust_manifest'))->exists();
    }
}
