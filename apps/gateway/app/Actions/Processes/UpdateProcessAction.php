<?php

declare(strict_types=1);

namespace App\Actions\Processes;

use App\Data\Processes\AddProcessData;
use App\Data\Processes\UpdateProcessData;
use App\Domain\DatabaseServers\DatabaseServerProcessOwnership;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Instances\InstanceNodeServiceTargets;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeLease;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessSpecification;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\RustProcessUpdate;
use App\Domain\Routes\CustomProxyProcessListener;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\SshProcessUserResolver;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Support\Facades\DB;

final readonly class UpdateProcessAction
{
    public function __construct(
        private ProcessRuntimeManager $runtime,
        private ProcessRuntimeLease $lease,
        private ProcessTargetResolver $targets,
        private ProcessSpecification $specifications,
        private SshProcessUserResolver $users,
        private DatabaseServerProcessOwnership $databaseServers,
        private CustomProxyProcessListener $listeners,
        private RustProcessUpdate $rust,
        private OperationIdempotency $idempotency,
    ) {}

    public function admit(Process $process, UpdateProcessData $update, ?Node $caller = null, ?string $requestId = null): Operation
    {
        if (($existing = $this->idempotency->replay('process.update')) !== null) {
            return $existing;
        }

        return $this->lease->run($process, fn (Process $leased): Operation => DB::transaction(function () use ($leased, $update, $caller, $requestId): Operation {
            if (($existing = $this->idempotency->replay('process.update')) !== null) {
                return $existing;
            }
            $fresh = Process::query()->lockForUpdate()->findOrFail($leased->id);
            $engine = $this->record($fresh, $update, direct: true);

            return app(ProcessOperationAdmission::class)->execute($fresh, 'update', caller: $caller, requestId: $requestId, engineUpdate: $engine);
        }));
    }

    /** Record validated desired intent only; the owning parent performs and projects the effects. */
    public function recordIntent(Process $process, UpdateProcessData $update): Process
    {
        return $this->lease->run($process, fn (Process $fresh): Process => DB::transaction(function () use ($fresh, $update): Process {
            $this->record($fresh, $update);

            return $fresh;
        }));
    }

    private function record(Process $fresh, UpdateProcessData $update, bool $direct = false): bool
    {
        $this->databaseServers->assertUpdatable($fresh, $update, direct: $direct);
        if (isset($fresh->runtime_config['preset'])) {
            throw new ResourceOperationException('process.option_invalid', 'Preset Processes cannot be updated.', 422);
        }
        $data = $update->forProcess($fresh);
        $target = $this->targets->forInstallation($fresh);
        if ($data->runtime !== ProcessRuntime::Systemd && GatewayReleaseHost::hasProcess($fresh) && GatewayReleaseHost::target($target->node) !== null) {
            throw new ResourceOperationException('process.target_unsupported', 'The serving Gateway runs its scheduler and Horizon as systemd units.', 409);
        }
        $engine = $direct && RustProcessUpdate::selects($fresh, $target, $data->command);
        if ($data->user !== null && $data->runtime === ProcessRuntime::Systemd) {
            $home = $engine ? $this->rust->home($target->node, $data->user) : $this->users->home($target->node, $data->user);
            $data = new AddProcessData(
                $data->targetType, $data->targetId, $data->name, $data->runtime,
                $data->command, $data->image, $data->workingDirectory ?? $home,
                $data->environment, $data->ports, $data->volumes, $data->restartPolicy,
                false, $data->keepAlive, user: $data->user, restartOnDeploy: $data->restartOnDeploy, requiredMountPaths: $data->requiredMountPaths,
            );
        }
        $this->specifications->assertOptions($data);
        $attributes = $this->specifications->attributes($data, $target);
        if ($engine && $fresh->runtime === ProcessRuntime::Systemd && $data->runtime === ProcessRuntime::Systemd
            && array_key_exists('environment_file', $fresh->runtime_config)) {
            $attributes['runtime_config']['environment_file'] = $fresh->runtime_config['environment_file'];
        }
        $update->assertPreservesOmittedFields($fresh, $attributes['runtime_config']);
        $candidate = clone $fresh;
        $candidate->fill($attributes);
        InstanceNodeServiceTargets::assertEndpointPreserved($fresh, $candidate);
        $this->listeners->assertPreservesRoutes($candidate);
        $retiredRuntime = $fresh->runtime !== $attributes['runtime'] ? $fresh->runtime : $fresh->retired_runtime;
        $fresh->fill($attributes);
        if ($fresh->desired_state === DesiredProcessState::Running) {
            $this->runtime->assertCanStart($fresh);
        }
        $fresh->retired_runtime = $retiredRuntime;
        $fresh->fill(['status' => LifecycleStatus::Provisioning, 'failed_step' => null, 'error_code' => null])->save();

        return $engine;
    }
}
