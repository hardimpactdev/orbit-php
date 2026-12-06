<?php

declare(strict_types=1);

namespace App\Providers;

use App\Console\Commands\AgentViewCommand;
use App\Console\Commands\AgentViewPublishCommand;
use App\Console\Commands\BootstrapControlPlanCommand;
use App\Console\Commands\BootstrapGatewayCommand;
use App\Console\Commands\BootstrapPlanCommand;
use App\Console\Commands\CaddyBuildCommand;
use App\Console\Commands\CheckProcessArtifactReleasesCommand;
use App\Console\Commands\CollectCiRunnerJobsCommand;
use App\Console\Commands\CollectCiRunnerStatesCommand;
use App\Console\Commands\FinalizeInterruptedActivitiesCommand;
use App\Console\Commands\InstallSwampReaderCredentialCommand;
use App\Console\Commands\MachineRecipeCommand;
use App\Console\Commands\NodeAddCommand;
use App\Console\Commands\NodeConvergeCommand;
use App\Console\Commands\NodeConvergeDigestCommand;
use App\Console\Commands\ProvisionNodeCommand;
use App\Console\Commands\ReconcilePeerDnsCommand;
use App\Console\Commands\RenderNodeRecipeCommand;
use App\Console\Commands\RenewSwampCredentialsCommand;
use App\Console\Commands\RoleAddCommand;
use App\Console\Commands\RuntimeHibernatorCommand;
use App\Console\Commands\ServePrivateDnsCommand;
use App\Domain\Gateway\GatewayCacheStore;
use App\Infrastructure\Broadcasting\ReverbBroadcaster;
use App\Infrastructure\Gateway\ResetGatewayWorkerRequest;
use App\Models\Instance;
use App\Support\ValidatedData;
use Illuminate\Broadcasting\BroadcastManager;
use Illuminate\Database\Eloquent\Relations\Relation;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\ServiceProvider;
use Laravel\Octane\Events\RequestTerminated;
use Laravel\Octane\Events\WorkerErrorOccurred;

final class ApplicationServiceProvider extends ServiceProvider
{
    public function boot(): void
    {
        $this->commands([
            InstallSwampReaderCredentialCommand::class,
            RenewSwampCredentialsCommand::class,
            AgentViewCommand::class,
            AgentViewPublishCommand::class,
            BootstrapGatewayCommand::class,
            BootstrapControlPlanCommand::class,
            BootstrapPlanCommand::class,
            CaddyBuildCommand::class,
            CheckProcessArtifactReleasesCommand::class,
            CollectCiRunnerJobsCommand::class,
            CollectCiRunnerStatesCommand::class,
            FinalizeInterruptedActivitiesCommand::class,
            MachineRecipeCommand::class,
            NodeAddCommand::class,
            NodeConvergeCommand::class,
            NodeConvergeDigestCommand::class,
            ProvisionNodeCommand::class,
            ReconcilePeerDnsCommand::class,
            RoleAddCommand::class,
            RenderNodeRecipeCommand::class,
            RuntimeHibernatorCommand::class,
            ServePrivateDnsCommand::class,
        ]);
        Event::listen([RequestTerminated::class, WorkerErrorOccurred::class], ResetGatewayWorkerRequest::class);

        $cache = config('cache');
        if (! is_array($cache)) {
            throw new \UnexpectedValueException('The Gateway cache configuration is invalid.');
        }
        $cache = ValidatedData::object($cache);
        if (! $this->app->runningConsoleCommand(GatewayCacheStore::RecoveryCommands)) {
            GatewayCacheStore::assertSupported($cache, $this->app->environment(), $this->app->configurationIsCached());
        }
        // Reverb event bodies carry text as UTF-8, so non-ASCII log lines keep their length (ADR 0153).
        $this->app->make(BroadcastManager::class)->extend(
            'reverb',
            fn ($app, array $config): ReverbBroadcaster => new ReverbBroadcaster($this->pusher($config), (bool) ($config['jsonp'] ?? false)),
        );
        Relation::morphMap([
            'instance' => Instance::class,
        ]);
    }
}
