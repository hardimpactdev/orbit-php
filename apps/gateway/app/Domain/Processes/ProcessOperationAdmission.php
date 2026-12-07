<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Actions\Operations\StartOperationAction;
use App\Domain\AppDev\VitePortAllocator;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Deployment\ProductionContainerUnits;
use App\Domain\Instances\RustInstanceUnregister;
use App\Domain\Nodes\GatewayRuntimeFiles;
use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Records a complete, single-Node intent. Contains no runtime execution. */
final readonly class ProcessOperationAdmission
{
    public const string AccountHomeToken = '/__orbit_process_account_home__';

    public function __construct(private StartOperationAction $operations, private ProcessTargetResolver $targets, private SystemdProcessRenderer $systemd, private DockerProcessRenderer $docker) {}

    /** `$namedInstanceId` is the Instance the caller named for a destroy; a container Process is removed only with its own. */
    public function execute(Process $process, string $verb, bool $created = false, bool $preserveRecord = false, ?Node $caller = null, ?string $requestId = null, ?int $namedInstanceId = null, bool $engineUpdate = false): Operation
    {
        return DB::transaction(function () use ($process, $verb, $created, $preserveRecord, $caller, $requestId, $namedInstanceId, $engineUpdate): Operation {
            self::assertNotUpgrading($process);
            if (Instance::isMorphType($process->owner_type) && RustInstanceUnregister::ownsInstance($process->owner_id)) {
                throw new ResourceOperationException('operation.target_busy', 'A checkout removal owns this Process.', 409);
            }
            // A Process an engine run holds stays fenced until its terminal receipt (docs/cli/process/engine/start.mmd).
            $lock = OperationStore::lockKey('process', $process->id);
            EngineTargetFence::free($lock);
            if (in_array($verb, ['start', 'stop', 'restart'], true) && $process->status === LifecycleStatus::Removing
                && $this->targets->forInspection($process)->container !== null) {
                // Its definition is gone; the default's next deployment removes it (docs/reference/development-containers.md#processes).
                throw new ResourceOperationException('process.removing', "Process [{$process->name}] is being removed: the Project removed its definition.", 409);
            }
            $input = $this->inputFor($process, $verb, $created, $preserveRecord, $caller);
            if (is_array($input['container'] ?? null) && isset($input['container']['instance_id']) && ! isset($input['container']['release']) && in_array($verb, ['create', 'update', 'destroy'], true)) {
                // A container Instance takes its Processes from the Project's development definitions, which a deployment installs.
                app(ContainerProcessChange::class)->assertAdmissible($process, $verb, $namedInstanceId);
            }
            if (in_array($verb, ['create', 'update'], true) && $process->runtime === ProcessRuntime::Systemd) {
                $input['activation_pending'] = $process->systemd_activation_pending || $process->systemd_activation_hash !== $input['content_hash'];
            }
            $nodeId = ValidatedData::integer($input['node_id']);
            $kind = 'process.'.$verb;
            $steps = $engineUpdate
                ? app(RustProcessUpdate::class)->steps($process, $this->targets->forInstallation($process), $input)
                : app(RustProcessLifecycle::class)->steps($kind, $process, $input);
            $operation = $this->operations->execute($kind, 'process', $process->id, $nodeId, $input, 'operator', $requestId,
                lockKey: $steps === [] ? null : $lock, start: $steps === []);
            if ($steps !== [] && $operation->wasRecentlyCreated) {
                EngineTargetFence::alone($operation);
                app(RustReceiptPlan::class)->bind($operation, $steps);
            }
            $process->forceFill(['status' => $verb === 'destroy' ? LifecycleStatus::Removing : LifecycleStatus::Provisioning,
                'failed_step' => null, 'error_code' => null,
                ...($engineUpdate && $process->runtime === ProcessRuntime::Systemd ? ['systemd_activation_pending' => $input['activation_pending']] : []),
                ...($verb === 'destroy' && $steps !== [] ? ['desired_state' => DesiredProcessState::Stopped] : []),
            ])->save();

            return $operation;
        });
    }

    /** An open `process.upgrade` holds its Process: no other mutation starts until it ends (docs/reference/processes-and-schedules.md#upgrade-a-process). */
    public static function assertNotUpgrading(Process $process): void
    {
        if (Operation::query()->where('kind', 'process.upgrade')->where('target_type', 'process')->where('target_id', $process->id)
            ->whereIn('status', OperationStatus::openValues())->exists()) {
            throw new ResourceOperationException('operation.target_busy', "An upgrade holds Process [{$process->name}].", 409);
        }
    }

    /** @return array<string, mixed> */
    public function inputFor(Process $process, string $verb, bool $created = false, bool $preserveRecord = false, ?Node $caller = null, ?ProcessTarget $target = null): array
    {
        $providedTarget = $target;
        $target ??= match ($verb) {
            'destroy' => $this->targets->forRemoval($process),
            'start', 'restart' => $this->targets->forStart($process),
            default => $this->targets->forInstallation($process),
        };
        if ($target->container === null && $process->isVpDev() && in_array($verb, ['create', 'update', 'start', 'restart'], true)) {
            $instance = $target->instance;
            if ($instance !== null) {
                app(VitePortAllocator::class)->assign($instance, recheck: true);
                $target = $providedTarget ?? $this->targets->forInstallation($process);
            }
        }

        return $this->inputForTarget($process, $verb, $target, created: $created, preserveRecord: $preserveRecord, caller: $caller);
    }

    /** DB-only description of a supplied admitted placement; no account or port discovery.
     * @return array<string,mixed>
     */
    public function inputForTarget(Process $process, string $verb, ProcessTarget $target, ?ManagedUserAccount $account = null, bool $created = false, bool $preserveRecord = false, ?Node $caller = null): array
    {
        if (isset($target->container['release']) && $target->instance !== null) {
            if ($process->runtime !== ProcessRuntime::Systemd) {
                throw new ResourceOperationException('process.target_unsupported', 'Production release containers use systemd Processes.', 409);
            }
            $process = ProductionContainerUnits::placed($process, $target->instance, routed: ! in_array($verb, ['stop', 'destroy'], true),
                members: ProductionContainerRelease::members($target->instance, ValidatedData::string($target->container['release'])));
        }
        $systemd = $process->runtime === ProcessRuntime::Systemd;
        $hostVite = $target->container === null && $process->isVpDev();
        $templateAccount = $account === null && $systemd && ! $process->isVpDev() && $target->certificateScope !== null;
        if ($templateAccount) {
            $account = new ManagedUserAccount($target->user, '__orbit_process_account_group__', self::AccountHomeToken);
        }
        $name = $systemd ? $this->systemd->unitName($process) : $this->docker->containerName($process);
        $input = ['process_id' => $process->id, 'node_id' => $target->node->id, 'name' => $name,
            'runtime' => $process->runtime->value, 'variant' => $hostVite && in_array($verb, ['create', 'update', 'start', 'restart'], true) ? 'vite' : $process->runtime->value, 'desired' => $process->desired_state->value,
            'on_demand' => $target->onDemandHostStart, 'created' => $created, 'preserve_record' => $preserveRecord,
            'caller_node_id' => $caller?->id,
            'vite' => $verb !== 'stop' && $systemd && $hostVite ? ['path' => SystemdProcessRenderer::viteEnvironmentPath($process->owner_id), 'instance_id' => $process->owner_id] : null];
        if (GatewayReleaseHost::hasProcess($process) && ($release = GatewayReleaseHost::target($target->node)) !== null) {
            $input['container'] = $release;
            if ($verb === 'destroy') {
                $fallback = $process->name === 'horizon' ? 'orbit-gateway-horizon.service' : 'orbit-gateway-schedule.service';
                $input['container']['fallback_unit'] = array_column(app(GatewayRuntimeFiles::class)->recorder(), 'unit', 'name')[$fallback] ?? '';
            }
        }
        if ($target->container !== null) {
            // The unit lives in the Instance container; Swamp acts on it through `incus exec` on the Node.
            $input['container'] = $target->container;
        }
        if (! $systemd && in_array($verb, ['start', 'stop', 'restart'], true)) {
            $input['image'] = $this->docker->containerInput($process, $target)['image'];
        }
        if ($systemd && in_array($verb, ['create', 'update'], true)) {
            $input['required_mount_paths'] = RequiredMountPaths::parse($process->runtime_config['required_mount_paths'] ?? []);
        }
        if ($target->productionReleaseLayout && ($process->desired_state === DesiredProcessState::Running || in_array($verb, ['start', 'restart'], true)) && $verb !== 'destroy' && $verb !== 'stop') {
            $input['directory'] = $target->defaultWorkingDirectory;
        }
        if (in_array($verb, ['create', 'update'], true)) {
            $input['keyed_runtime_digest'] = true;
            if ($systemd) {
                $content = $this->systemd->render($process, $target, $account);
                if ($templateAccount) {
                    $input['account_user'] = $target->user;
                }
                $input += ['content_hash' => hash('sha256', $content), 'activation_pending' => $process->systemd_activation_pending];
            } else {
                $input['spec'] = $this->docker->specHash($process, $target);
            }
        }
        if ($process->retired_runtime !== null && in_array($verb, ['create', 'update', 'destroy'], true)) {
            $retired = clone $process;
            $retired->runtime = $process->retired_runtime;
            $input += ['retired_runtime' => $retired->runtime->value,
                'retired_name' => $retired->runtime === ProcessRuntime::Systemd ? $this->systemd->unitName($retired) : $this->docker->containerName($retired)];
        }

        if ($hostVite && in_array($verb, ['create', 'update', 'start', 'restart'], true) && $target->instance !== null) {
            $instance = $target->instance;
            $marker = RuntimeHibernation::awakePath(RuntimeHibernation::key($instance->id));
            $input['vite_plan'] = [
                'suspend' => ['operation' => 'suspend', 'marker' => $marker],
                'environment' => ['operation' => 'environment', 'application' => $instance->source_is_laravel === true ? $instance->applicationDirectory() : $instance->checkout_path,
                    'path' => SystemdProcessRenderer::viteEnvironmentPath($instance->id), 'instance_id' => $instance->id, 'marker' => $marker,
                    'content' => "# Orbit Instance {$instance->id}\nORBIT_DEV_SERVER_PORT={$instance->vite_port}\n"],
                'awake' => ['operation' => 'awake', 'marker' => $marker],
                'listener' => ['unit' => $this->systemd->unitName($process), 'port' => $instance->vite_port, 'process_id' => $process->id, 'probe' => true],
            ];
        }

        return $input;
    }
}
