<?php

declare(strict_types=1);

namespace App\Actions\Instances;

use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Environment\ContainerConnectionEnvironment;
use App\Domain\Instances\Environment\InstanceEnvironmentContextResolver;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentSync;
use App\Domain\Instances\Environment\ObservedInstanceEnvironment;
use App\Domain\Instances\Environment\RustInstanceEnvironmentSync;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class StartInstanceEnvironmentSyncAction
{
    public function __construct(private OperationIdempotency $idempotency,
        private InstanceEnvironmentContextResolver $contexts, private NativeInstanceEnvironmentSync $sync, private ObservedInstanceEnvironment $observed) {}

    /**
     * `$force` replaces a file whose keys the Node agent has not reported, or that holds keys stored configuration lacks. A container
     * Instance's `.env` is never rendered again: there the sync writes only the attached connections' keys in place.
     */
    public function execute(Instance $instance, ?string $caller = null, ?string $requestId = null, bool $force = false): Operation
    {
        if ($instance->runtime()->exists()) {
            $start = fn (): Operation => app(ContainerConnectionEnvironment::class)->start($instance, $caller, $requestId);
            $scope = $this->idempotency;

            // The request's key keys the container kind instead.
            return $scope->key === null || $scope->fingerprint === null ? $start()
                : $scope->under(ContainerConnectionEnvironment::Kind, $scope->key, $scope->fingerprint, $start);
        }
        if (($replay = $this->idempotency->replay('instance.sync_environment')) !== null) {
            return $replay;
        }
        InstanceContainer::assertCheckout($instance);

        return DB::transaction(function () use ($instance, $caller, $requestId, $force): Operation {
            $target = ProductionContainerRelease::target($instance->refresh());
            $context = $this->contexts->resolve($instance, true, productionContainer: $target !== null);
            if (! $instance->environmentValues()->exists()) {
                throw new ResourceOperationException('env.configuration_missing', 'Import or store environment configuration before synchronization.', 409);
            }
            // A host checkout's file is checked here from the key names the Node agent reports. In a serving release container
            // the engine's planner reads each live file's key names and Git's tracked status before its first write.
            $testingSkip = $target === null ? $this->observed->admit($instance, $context, $force) : null;
            // The serving release keeps the Valkey routes it was selected with; a changed route needs a deploy.
            $input = ['instance_id' => $instance->id, 'direct_environment' => $this->sync->plan($context, includeRuntime: $target === null, testingSkip: $testingSkip,
                releaseMembers: $target === null ? null : ProductionContainerRelease::members($instance, ValidatedData::string($target['release'])))];
            if ($target !== null) {
                $input['production_control'] = $target;
                $input['force'] = $force;
            }

            // Every placement runs on the Rust engine, or is refused with nothing recorded: a host checkout or production home
            // as a bound receipt graph, the serving release container through the engine's planner.
            return $target === null
                ? app(RustInstanceEnvironmentSync::class)->admit($context, $input, $caller, $requestId)
                : app(RustInstanceEnvironmentSync::class)->admitRelease($context, $instance, $input, $caller, $requestId);
        });
    }
}
