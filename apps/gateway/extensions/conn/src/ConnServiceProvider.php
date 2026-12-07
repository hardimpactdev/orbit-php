<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn;

use App\Console\Scheduling\GatewaySchedule;
use App\Domain\Activity\ActivityInputRedaction;
use App\Domain\Engine\NatsProfileAuthenticator;
use App\Domain\Engine\NatsTargetAuthenticator;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Gateway\GatewayQueue;
use App\Domain\Instances\InstanceLifecycleContribution;
use App\Domain\Instances\InstanceThreadContribution;
use App\Domain\Instances\Power\InstanceAgentActivity;
use App\Domain\Nodes\NodeAccessRemovalHook;
use App\Domain\Nodes\NodeAccessRemovalTransactionHook;
use App\Domain\Nodes\NodeRemovalHook;
use App\Domain\Operations\DirectOperationContribution;
use App\Domain\Operations\DirectReceiptContribution;
use App\Domain\Operations\OperationRecordCoordinator;
use App\Domain\RoutedClients\RoutedClientApply;
use App\Domain\Tasks\ModelCostEstimator;
use App\Infrastructure\Gateway\GatewayQueueRedis;
use App\Models\AgentThread;
use App\Providers\ExtensionServiceProvider;
use Illuminate\Console\Scheduling\Schedule;
use Orbit\Extensions\Conn\Actions\RecordConnThreadUsageAction;
use Orbit\Extensions\Conn\Console\AdvanceConnOwedWorkCommand;
use Orbit\Extensions\Conn\Console\EnrolConnManagedTargetCommand;
use Orbit\Extensions\Conn\Console\PruneConnAttentionEventsCommand;
use Orbit\Extensions\Conn\Console\ReadConnThreadsCommand;
use Orbit\Extensions\Conn\Console\RenewConnEnvironmentsCommand;
use Orbit\Extensions\Conn\Console\SetConnPushCredentialsCommand;
use Orbit\Extensions\Conn\Console\ShowConnPushCredentialsCommand;
use Orbit\Extensions\Conn\Domain\ConnAgentActivity;
use Orbit\Extensions\Conn\Domain\ConnDirectOperations;
use Orbit\Extensions\Conn\Domain\ConnInstanceLifecycle;
use Orbit\Extensions\Conn\Domain\ConnModelCostEstimator;
use Orbit\Extensions\Conn\Domain\ConnNodeAccessRemoval;
use Orbit\Extensions\Conn\Domain\ConnNodeRemoval;
use Orbit\Extensions\Conn\Domain\ConnProfileEvents;
use Orbit\Extensions\Conn\Domain\ConnProviderStarts;
use Orbit\Extensions\Conn\Domain\ConnReceiptProjections;
use Orbit\Extensions\Conn\Domain\ConnReservations;
use Orbit\Extensions\Conn\Domain\ConnServerLifetimes;
use Orbit\Extensions\Conn\Domain\ConnThreadIndex;
use Orbit\Extensions\Conn\Domain\Managed\ConnManagedNoticePublisher;
use Orbit\Extensions\Conn\Domain\Managed\ConnManagedRevocation;
use Orbit\Extensions\Conn\Domain\Managed\ConnManagedTargets;
use Orbit\Extensions\Conn\Domain\Managed\NatsConnManagedNoticePublisher;
use Orbit\Extensions\Conn\Domain\Push\ApnsClient;
use Orbit\Extensions\Conn\Domain\Push\ApnsJwtProvider;
use Orbit\Extensions\Conn\Domain\T3ServerClient;
use Orbit\Extensions\Conn\Infrastructure\ConnActivityInputRedaction;
use Orbit\Extensions\Conn\Infrastructure\ConnRoutedClientApply;
use Orbit\Extensions\Conn\Infrastructure\HttpApnsClient;
use Orbit\Extensions\Conn\Infrastructure\HttpConnServerLifetimes;
use Orbit\Extensions\Conn\Infrastructure\HttpT3ServerClient;
use Orbit\Extensions\Conn\Jobs\PollConnHostThreadsJob;

/** The conn extension: Conn devices, shared profiles, and T3 server pairing ([Conn layer](/reference/conn)). */
final class ConnServiceProvider extends ExtensionServiceProvider
{
    /** @var array<class-string, class-string> */
    public array $bindings = [
        NatsProfileAuthenticator::class => ConnProfileEvents::class,
        NatsTargetAuthenticator::class => ConnManagedTargets::class,
        T3ServerClient::class => HttpT3ServerClient::class,
        ConnServerLifetimes::class => HttpConnServerLifetimes::class,
        ConnManagedNoticePublisher::class => NatsConnManagedNoticePublisher::class,
        RoutedClientApply::class => ConnRoutedClientApply::class,
    ];

    /** @var array<class-string, class-string> */
    public array $singletons = [
        ApnsJwtProvider::class => ApnsJwtProvider::class,
        ApnsClient::class => HttpApnsClient::class,
    ];

    public function name(): string
    {
        return 'conn';
    }

    public function description(): string
    {
        return 'Conn devices sign in as Nodes, share settings through profiles, and pair with registered T3 servers.';
    }

    public function register(): void
    {
        $this->contribute(DirectOperationContribution::class, ConnDirectOperations::class);
        $this->contribute(DirectReceiptContribution::class, ConnReceiptProjections::class);
        // Reserved clones that nobody finalized expire and are destroyed (/reference/conn#reserve-a-clone).
        $this->contribute(OperationRecordCoordinator::class, ConnReservations::class);
        $this->contribute(ActivityInputRedaction::class, ConnActivityInputRedaction::class);
        $this->contribute(InstanceLifecycleContribution::class, ConnInstanceLifecycle::class);
        $this->contribute(InstanceAgentActivity::class, ConnAgentActivity::class);
        $this->contribute(NodeAccessRemovalHook::class, ConnNodeAccessRemoval::class);
        $this->contribute(NodeAccessRemovalTransactionHook::class, ConnManagedRevocation::class);
        $this->contribute(NodeRemovalHook::class, ConnNodeRemoval::class);
        $this->contribute(InstanceThreadContribution::class, ConnThreadIndex::class);
        $this->contribute(ModelCostEstimator::class, ConnModelCostEstimator::class);
    }

    public function boot(): void
    {
        $this->loadMigrationsFrom(__DIR__.'/../database/migrations');
        $this->loadRoutesFrom(__DIR__.'/../routes/api.php');
        // Late-linking an agent thread to a Conn thread applies any already-stored Conn usage without waiting for another push.
        AgentThread::saved(static function (AgentThread $thread): void {
            if (! app(ExtensionStore::class)->enabled('conn')) {
                return;
            }
            if (($thread->wasRecentlyCreated || $thread->wasChanged(['external_id', 'node_id']))
                && $thread->node_id !== null
                && $thread->external_id !== ''
                && ! $thread->isPending()) {
                app(RecordConnThreadUsageAction::class)->applyStoredToAgentThread($thread);
            }
        });
        $this->commands([
            RenewConnEnvironmentsCommand::class,
            AdvanceConnOwedWorkCommand::class,
            ReadConnThreadsCommand::class,
            EnrolConnManagedTargetCommand::class,
            PruneConnAttentionEventsCommand::class,
            SetConnPushCredentialsCommand::class,
            ShowConnPushCredentialsCommand::class,
        ]);
        // Hourly, so a container started after its session ended soon gets a new one; each tick admits only the due ones.
        $this->callAfterResolving(Schedule::class, static function (Schedule $schedule): void {
            GatewaySchedule::command($schedule, 'conn:environments:renew', uniqueFor: 3000, overlapMinutes: 50)->hourly()
                ->when(static fn (): bool => app(ExtensionStore::class)->enabled('conn'));
            $schedule->call(static fn () => app(ConnProviderStarts::class)->dispatch())
                ->name('conn:provider-starts')->everyFiveSeconds()->withoutOverlapping(1);
            // Owed revokes and cleanups that no Operation end or wake will admit, such as a failed one, start again (/reference/conn#owed-work).
            GatewaySchedule::command($schedule, 'conn:owed-work:advance', uniqueFor: 240, overlapMinutes: 4)->everyFiveMinutes()
                ->when(static fn (): bool => app(ExtensionStore::class)->enabled('conn'));
            // Every minute while the operator's switch is on, on `problems`, so it waits behind task work and never on `operations`.
            GatewaySchedule::command($schedule, 'conn:threads:read', uniqueFor: 120, overlapMinutes: 2, queue: GatewayQueue::Problems)->everyMinute()
                ->when(static fn (): bool => ConnThreadIndex::reads() && app(ExtensionStore::class)->enabled('conn'));
            GatewaySchedule::job($schedule, new PollConnHostThreadsJob)->everyFiveSeconds()
                ->when(static fn (): bool => GatewayQueueRedis::configured() && app(ExtensionStore::class)->enabled('conn'));
            GatewaySchedule::command($schedule, 'conn:push:prune-events', uniqueFor: 3600, overlapMinutes: 60, queue: GatewayQueue::Problems)->daily();
        });
    }
}
