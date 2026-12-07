<?php

declare(strict_types=1);

namespace App\Actions\Clusters;

use App\Actions\Routes\ConvergeRouteAction;
use App\Data\Clusters\UpdateClusterData;
use App\Domain\AppDev\ClusterRouterDnsSelectionReconciler;
use App\Domain\Clusters\ActiveTldScopeGuard;
use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Domain\Clusters\ClusterState;
use App\Domain\Firewall\RouterLanIngressReconciler;
use App\Domain\Routes\RouteMutationReconciler;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Cluster;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Throwable;

final readonly class UpdateClusterAction
{
    public function __construct(
        private ActiveTldScopeGuard $tldScope,
        private ClusterRouterOperationLock $routerOperations,
        private ?RouteMutationReconciler $routes = null,
        private ?ConvergeRouteAction $convergeRoute = null,
        private ?RouterLanIngressReconciler $lanIngress = null,
        private ?ClusterRouterDnsSelectionReconciler $dnsSelection = null,
    ) {}

    public function execute(Cluster $cluster, UpdateClusterData $data): Cluster
    {
        if (! $data->tldProvided && ! $data->stateProvided) {
            return $this->update($cluster->id, $data);
        }

        return $this->routerOperations->run(
            $cluster->id,
            fn (): Cluster => $this->update($cluster->id, $data),
        );
    }

    public function activate(Cluster $cluster): Cluster
    {
        $data = new UpdateClusterData(
            nameProvided: false, name: null, tldProvided: false, tld: null,
            stateProvided: true, state: ClusterState::Active,
        );

        return $this->routerOperations->run(
            $cluster->id,
            fn (): Cluster => $this->update($cluster->id, $data, activation: true),
        );
    }

    private function update(int $clusterId, UpdateClusterData $data, bool $activation = false): Cluster
    {
        $current = Cluster::query()->findOrFail($clusterId);
        $stateChanging = $data->stateProvided
            && $data->state instanceof ClusterState
            && $data->state !== $current->state;

        $proposedTld = $data->tldProvided ? $data->tld : $current->tld;
        $proposedState = $data->state ?? $current->state;
        $tldChanging = $data->tldProvided && $proposedTld !== $current->tld;
        $convergeState = $activation || $stateChanging;
        $selectionChanging = $data->tldProvided || $convergeState;

        if ($convergeState || $tldChanging) {
            foreach ($this->routeReconciler()->activePrivatePlacementChanges(
                clusterOverrides: [$clusterId => ['tld' => $proposedTld, 'state' => $proposedState]],
                activation: $activation,
            ) as $change) {
                if ($change['route']->isAnalyticsTracking()) {
                    $this->convergeRoute()->assertConvergible($change['route'], $change['domain'], allowGenerated: true);
                }
            }
        }

        if ($tldChanging && ! $stateChanging) {
            $this->tldScope->assertClusterTldAvailable($current, $proposedTld, $proposedState);
            $this->assertActiveRouterIfRequired($current, $proposedTld, $proposedState);
            $this->convergeGeneratedPrivateDomains($current, $proposedTld, $current->tld, $proposedState);
        }

        if ($activation) {
            $this->tldScope->assertClusterTldAvailable($current, $proposedTld, $proposedState);
            $this->assertActiveRouterIfRequired($current, $proposedTld, $proposedState);
        }

        try {
            if ($convergeState) {
                $this->lanIngress()->expand(
                    clusterOverrides: [$clusterId => ['state' => $proposedState]],
                    clusterIds: [$clusterId],
                );
            }
        } catch (Throwable $exception) {
            if ($activation) {
                $this->cleanupActivation($clusterId, $exception, dns: false);
            }

            throw $exception;
        }

        try {
            if ($selectionChanging) {
                $this->dnsSelection()->expand(
                    clusterOverrides: [$clusterId => [
                        'tld' => $proposedTld,
                        'state' => $proposedState,
                    ]],
                    clusterIds: [$clusterId],
                );
            }
        } catch (Throwable $exception) {
            if ($activation) {
                $this->cleanupActivation($clusterId, $exception, dns: true);
            } elseif ($stateChanging) {
                $this->lanIngress()->prune(clusterIds: [$clusterId]);
            }

            throw $exception;
        }

        try {
            if ($convergeState && ! $tldChanging) {
                $this->convergeActivePrivateRoutes($current, $proposedState, $proposedTld, $activation);
            }

            $updated = DB::transaction(function () use ($clusterId, $data): Cluster {
                $locked = Cluster::query()->lockForUpdate()->findOrFail($clusterId);
                $proposedTld = $data->tldProvided ? $data->tld : $locked->tld;
                $proposedState = $data->state ?? $locked->state;

                $this->tldScope->assertClusterTldAvailable($locked, $proposedTld, $proposedState);
                $this->assertActiveRouterIfRequired($locked, $proposedTld, $proposedState);

                $updates = [];

                if ($data->nameProvided) {
                    $updates['name'] = $data->name;
                }

                if ($data->tldProvided) {
                    $updates['tld'] = $data->tld;
                }

                if ($data->stateProvided) {
                    $updates['state'] = $data->state;
                }

                if ($proposedTld !== $locked->tld || $proposedState !== $locked->state) {
                    $this->routeReconciler()->reconcile(
                        clusterOverrides: [
                            $locked->id => ['tld' => $proposedTld, 'state' => $proposedState],
                        ],
                        baselineClusterOverrides: [
                            $locked->id => ['tld' => $locked->tld, 'state' => $locked->state],
                        ],
                    );
                }

                $locked->update($updates);

                return $locked->refresh();
            });
        } catch (Throwable $exception) {
            if ($activation) {
                // Keep both serving placements and their expanded ingress while a Route can resume.
                if (! app(CommandDeadline::class)->causedTimeout($exception)) {
                    $this->cleanupActivation($clusterId, $exception, dns: true);
                }
            } else {
                if ($selectionChanging) {
                    $this->dnsSelection()->prune(clusterIds: [$clusterId]);
                }

                if ($stateChanging) {
                    $this->lanIngress()->prune(clusterIds: [$clusterId]);
                }
            }

            throw $exception;
        }

        if ($activation) {
            $deadline = app(CommandDeadline::class);
            $deadline->cap(1.0);
            $deadline->cleanup(function () use ($clusterId, $deadline): void {
                $this->dnsSelection()->prune(clusterIds: [$clusterId]);
                $this->lanIngress()->prune(clusterIds: [$clusterId]);
                $deadline->cap(1.0);
            });
        } else {
            if ($selectionChanging) {
                $this->dnsSelection()->prune(clusterIds: [$clusterId]);
            }

            if ($stateChanging) {
                $this->lanIngress()->prune(clusterIds: [$clusterId]);
            }
        }

        return $updated;
    }

    private function cleanupActivation(int $clusterId, Throwable $failure, bool $dns): void
    {
        try {
            app(CommandDeadline::class)->cleanup(function () use ($clusterId, $dns): void {
                if ($dns) {
                    $this->dnsSelection()->prune(clusterIds: [$clusterId]);
                }
                $this->lanIngress()->prune(clusterIds: [$clusterId]);
            });
        } catch (Throwable $cleanupFailure) {
            Log::warning('Cluster activation cleanup did not finish.', [
                'cluster_id' => $clusterId,
                'failure' => $failure::class,
                'cleanup_failure' => $cleanupFailure::class,
            ]);
        }
    }

    private function convergeGeneratedPrivateDomains(
        Cluster $cluster,
        ?string $tld,
        ?string $previousTld,
        ClusterState $state,
    ): void {
        $changes = $this->routeReconciler()->generatedPrivateDomainChanges(
            clusterOverrides: [$cluster->id => ['tld' => $tld, 'state' => $state]],
            baselineClusterOverrides: [$cluster->id => ['tld' => $previousTld, 'state' => $cluster->state]],
        );

        foreach ($changes as $change) {
            $this->convergeRoute()->assertConvergible($change['route'], $change['domain'], allowGenerated: true);
        }

        foreach ($changes as $change) {
            $this->convergeRoute()->execute($change['route'], $change['domain'], allowGenerated: true);
        }
    }

    private function convergeActivePrivateRoutes(
        Cluster $cluster,
        ClusterState $proposedState,
        ?string $proposedTld,
        bool $activation,
    ): void {
        $overrides = [$cluster->id => ['tld' => $proposedTld, 'state' => $proposedState]];
        $reconciler = $this->routeReconciler();
        $reconciler->validate(clusterOverrides: $overrides);

        $changes = $reconciler->activePrivatePlacementChanges(clusterOverrides: $overrides, activation: $activation);
        $converged = [];

        // Every Route is checked before the first one moves, so a refusal leaves them all in place.
        foreach ($changes as $change) {
            $this->convergeRoute()->assertConvergible(
                $change['route'],
                $change['domain'],
                allowGenerated: $change['route']->provenance === RouteProvenance::Generated,
            );
        }

        foreach ($changes as $change) {
            $converged[] = $this->convergeRoute()->execute(
                $change['route'],
                $change['domain'],
                allowGenerated: $change['route']->provenance === RouteProvenance::Generated,
                placement: $change['placement'],
                deferPlacementWithdrawal: true,
            );
        }

        // One wait for private DNS answers to expire covers every Route this change moved.
        $this->convergeRoute()->completePlacements($converged);
    }

    private function assertActiveRouterIfRequired(Cluster $cluster, ?string $tld, ClusterState $state): void
    {
        if ($state !== ClusterState::Active || $tld === null) {
            return;
        }

        $hasActiveRouter = $cluster
            ->routerAssignment()
            ->whereHas('node', static fn ($query) => $query->where('status', LifecycleStatus::Active))
            ->exists();

        if ($hasActiveRouter) {
            return;
        }

        throw new ResourceOperationException(
            errorCode: 'cluster.router_required',
            message: "Cluster [{$cluster->name}] requires one active Router.",
            status: 409,
        );
    }

    private function routeReconciler(): RouteMutationReconciler
    {
        return $this->routes ?? app(RouteMutationReconciler::class);
    }

    private function convergeRoute(): ConvergeRouteAction
    {
        return $this->convergeRoute ?? app(ConvergeRouteAction::class);
    }

    private function lanIngress(): RouterLanIngressReconciler
    {
        return $this->lanIngress ?? app(RouterLanIngressReconciler::class);
    }

    private function dnsSelection(): ClusterRouterDnsSelectionReconciler
    {
        return $this->dnsSelection ?? app(ClusterRouterDnsSelectionReconciler::class);
    }
}
