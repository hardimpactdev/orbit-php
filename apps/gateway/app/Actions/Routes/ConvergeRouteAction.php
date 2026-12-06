<?php

declare(strict_types=1);

namespace App\Actions\Routes;

use App\Domain\AppDev\DevelopmentProjectionOperationLock;
use App\Domain\AppDev\PrivateDnsAnswerExpiry;
use App\Domain\Instances\DevelopmentInstanceConfigurator;
use App\Domain\Instances\Environment\InstanceEnvironmentOperationLock;
use App\Domain\Instances\Environment\InstanceEnvironmentRouteDomain;
use App\Domain\Instances\Environment\InstanceRouteEnvironmentSynchronizer;
use App\Domain\Instances\InstanceSourceProfileGuard;
use App\Domain\Instances\InstanceState;
use App\Domain\Routes\BoundedRouteDnsGrace;
use App\Domain\Routes\RouteDomain;
use App\Domain\Routes\RouteDomainProjector;
use App\Domain\Routes\RoutePlacement;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteReconciliationGuard;
use App\Domain\Routes\RouteRemovalNode;
use App\Domain\Routes\RouteRemovalStep;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Shared\StoredInteger;
use App\Domain\WebSocket\WebSocketRouteSelection;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Route;
use App\Models\RouteRemovalResidue;
use App\Models\RouteTarget;
use Carbon\CarbonInterface;
use Closure;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class ConvergeRouteAction
{
    public function __construct(
        private RouteDomainProjector $projection,
        private DevelopmentInstanceConfigurator $configuration,
        private InstanceRouteEnvironmentSynchronizer $routeEnvironment,
        private InstanceEnvironmentOperationLock $environmentOperations,
        private DevelopmentProjectionOperationLock $owner,
        private PrivateDnsAnswerExpiry $dnsAnswers = new PrivateDnsAnswerExpiry,
    ) {}

    /**
     * A placement change moves private DNS before it withdraws the old placement, and waits for
     * cached answers to expire in between without holding the projection or environment owners.
     * With `$deferPlacementWithdrawal`, the caller waits once for all its Routes through
     * `completePlacements()` instead.
     */
    public function execute(
        Route $route,
        string $domain,
        ?RoutePublication $publication = null,
        bool $allowGenerated = false,
        ?RoutePlacement $placement = null,
        bool $deferPlacementWithdrawal = false,
    ): Route {
        $this->assertNativeAnalytics($route);

        if ($domain !== $route->domain || ($publication !== null && $publication !== $route->publication)) {
            WebSocketRouteSelection::assertMutable($route);
        }
        $domain = RouteDomain::validate($domain);
        $targetIds = $this->targetIds($route);

        try {
            return $this->owned($targetIds, fn (): Route => $this->convergeOwned(
                $route->id,
                $domain,
                $targetIds,
                $publication,
                $allowGenerated,
                $placement,
            ));
        } catch (PlacementWithdrawalPending $pending) {
            if (! $pending->restores() && $deferPlacementWithdrawal) {
                return Route::query()->with('targets')->findOrFail($pending->routeId);
            }

            $this->waitForDnsGrace(Route::query()->find($pending->routeId)?->transition_dns_moved_at);

            $failure = $pending->failure;
            if ($failure instanceof Throwable) {
                $this->owned($targetIds, fn (): ?Route => $this->restorePlacementOwned($pending->routeId));

                throw $failure;
            }

            return $this->owned($targetIds, fn (): ?Route => $this->completePlacementOwned($pending->routeId))
                ?? Route::query()->with('targets')->findOrFail($pending->routeId);
        }
    }

    /**
     * Finishes the placement changes that `execute()` deferred: one wait for private DNS answers to
     * expire, then each withdrawal under the owners after reading its Route again.
     *
     * @param  iterable<Route>  $routes
     */
    public function completePlacements(iterable $routes): void
    {
        $routeList = [];

        foreach ($routes as $route) {
            $this->assertNativeAnalytics($route);
            $routeList[] = $route;
        }

        $pending = collect($routeList)
            ->map(static fn (Route $route): ?Route => Route::query()->find($route->id))
            ->filter(fn (?Route $route): bool => $route instanceof Route && $this->awaitsPlacementWithdrawal($route))
            ->values();

        if ($pending->isEmpty()) {
            return;
        }

        $this->waitForDnsGrace(...$pending->map(static fn (Route $route) => $route->transition_dns_moved_at)->all());

        foreach ($pending as $route) {
            $this->owned($this->targetIds($route), fn (): ?Route => $this->completePlacementOwned($route->id));
        }
    }

    /**
     * Refuses a Route change that `execute()` would refuse before it changes anything, so a caller
     * that moves many Routes can check every one of them before it moves the first. It checks the
     * same domain change conflicts and target eligibility as `execute()`.
     */
    public function assertConvergible(Route $route, string $domain, bool $allowGenerated = false): void
    {
        $route = $this->storedRoute($route->id);

        if (! $route instanceof Route) {
            return;
        }
        $this->assertNativeAnalytics($route);

        $domain = RouteDomain::validate($domain);

        if ($route->replaced_by_route_id !== null) {
            $replacement = Route::query()->find($route->replaced_by_route_id);

            if (! $replacement instanceof Route || $replacement->domain !== $domain) {
                $this->refuseDomainChangeConflict();
            }
        }

        if ($route->replaced_by_route_id === null && $route->replacement_step !== null && $route->domain !== $domain) {
            $this->refuseDomainChangeConflict();
        }

        $this->eligibleTargets(
            $route,
            allowRetiring: $route->status === RouteStatus::Retiring,
            allowGenerated: $allowGenerated,
        );
    }

    private function refuseDomainChangeConflict(): never
    {
        throw new ResourceOperationException(
            errorCode: 'route.domain_change_conflict',
            message: 'The Route already has another domain change in progress.',
            status: 409,
        );
    }

    private function waitForDnsGrace(?CarbonInterface ...$movedAt): void
    {
        $deadline = app(CommandDeadline::class);
        if ($deadline->isBounded()) {
            new BoundedRouteDnsGrace($this->dnsAnswers, $deadline)->waitAfter(...$movedAt);

            return;
        }

        $this->dnsAnswers->waitAfter(...$movedAt);
    }

    private function assertNativeAnalytics(Route $route): void
    {
        if ($route->isAnalyticsTracking()) {
            throw new ResourceOperationException(
                'route.analytics_native_required',
                'Analytics tracking placement requires its native Route workflow.',
                409,
            );
        }
    }

    /**
     * @template TResult
     *
     * @param  list<int>  $targetIds
     * @param  callable(): TResult  $operation
     * @return TResult
     */
    private function owned(array $targetIds, callable $operation): mixed
    {
        if (app(CommandDeadline::class)->isBounded()) {
            // The Cluster activation owner is held by the caller. Commit Route checkpoints
            // under the projection owner before publication workers read them.
            return $this->owner->run($operation(...));
        }

        return $this->environmentOperations->run(
            $targetIds,
            fn (): mixed => $this->owner->run($operation(...)),
        );
    }

    /** @return list<int> */
    private function targetIds(Route $route): array
    {
        return array_values($route
            ->targets()
            ->orderBy('position')
            ->orderBy('instance_id')
            ->pluck('instance_id')
            ->map(static fn (mixed $id): int => StoredInteger::from($id))
            ->all());
    }

    private function awaitsPlacementWithdrawal(Route $route): bool
    {
        return $route->hasPlacementTransition()
            && $route->replacement_step === RouteReplacementStep::DatabaseCutover;
    }

    /** Withdraws the old placement once private DNS moved and cached answers can have expired. */
    private function completePlacementOwned(int $routeId): ?Route
    {
        $route = $this->storedRoute($routeId);

        if (
            ! $route instanceof Route
            || ! $route->hasPlacementTransition()
            || ! in_array($route->replacement_step, [RouteReplacementStep::DatabaseCutover, RouteReplacementStep::Cleanup], true)
        ) {
            return $route;
        }

        // Another operation moved private DNS again during the wait; it withdraws after its own
        // grace period, so a later move never shortens it.
        if (
            $route->replacement_step === RouteReplacementStep::DatabaseCutover
            && $this->dnsAnswers->remainingAfter($route->transition_dns_moved_at) > 0
        ) {
            return $route;
        }

        return $this->withdrawPlacement(
            $route,
            $this->candidateWithPlacement($route, new RoutePlacement(
                nodeId: $route->node_id,
                clusterId: $route->cluster_id,
                effectiveTld: null,
            )),
            $this->eligibleTargets($route, allowGenerated: true),
        );
    }

    /**
     * Withdraws the candidate placement of a failed change once private DNS moved back and cached
     * answers can have expired. A retry that moved the change on in the meantime owns it instead.
     */
    private function restorePlacementOwned(int $routeId): ?Route
    {
        $route = $this->storedRoute($routeId);

        if (
            ! $route instanceof Route
            || ! $route->hasPlacementTransition()
            || $route->failed_step === null
            || $this->forwardRank($route->replacement_step) >= $this->forwardRank(RouteReplacementStep::DatabaseCutover)
            || $this->dnsAnswers->remainingAfter($route->transition_dns_moved_at) > 0
        ) {
            return $route;
        }

        $this->withdrawCandidatePlacement(
            $route,
            $this->candidateWithPlacement($route, new RoutePlacement(
                nodeId: $route->node_id,
                clusterId: $route->cluster_id,
                effectiveTld: null,
            )),
            $this->candidateWithPlacement($route, new RoutePlacement(
                nodeId: $route->transition_node_id,
                clusterId: $route->transition_cluster_id,
                effectiveTld: null,
            )),
            $this->eligibleTargets($route, allowGenerated: true),
        );

        return $route;
    }

    private function storedRoute(int $routeId): ?Route
    {
        return Route::query()
            ->with(['targets.instance.project', 'targets.instance.node', 'cluster.routerAssignment.node'])
            ->find($routeId);
    }

    /** @param list<int> $expectedTargetIds */
    private function convergeOwned(
        int $routeId,
        string $domain,
        array $expectedTargetIds,
        ?RoutePublication $publication = null,
        bool $allowGenerated = false,
        ?RoutePlacement $placement = null,
    ): Route {
        $route = Route::query()
            ->with(['targets.instance.project', 'targets.instance.node', 'cluster.routerAssignment.node'])
            ->findOrFail($routeId);

        if ($route->replaces_route_id !== null) {
            $current = Route::query()
                ->with(['targets.instance.project', 'targets.instance.node', 'cluster.routerAssignment.node'])
                ->find($route->replaces_route_id);

            if ($current instanceof Route) {
                if ($route->domain !== $domain) {
                    throw new ResourceOperationException(
                        errorCode: 'route.domain_change_conflict',
                        message: 'The Route already has another domain change in progress.',
                        status: 409,
                    );
                }

                return $this->convergeOwned(
                    $current->id,
                    $domain,
                    $expectedTargetIds,
                    $publication,
                    $allowGenerated,
                    $placement,
                );
            }
        }

        if ($route->status === RouteStatus::Retiring && $route->replaced_by_route_id !== null) {
            $replacement = Route::query()
                ->with(['targets.instance.project', 'targets.instance.node'])
                ->findOrFail($route->replaced_by_route_id);

            if ($replacement->domain !== $domain) {
                throw new ResourceOperationException(
                    errorCode: 'route.domain_change_conflict',
                    message: 'The Route already has another domain change in progress.',
                    status: 409,
                );
            }

            $this->assertTargetsUnchanged($route, $expectedTargetIds);

            if (
                $replacement->publication !== RoutePublication::Public
                || $this->forwardRank($replacement->replacement_step)
                    >= $this->forwardRank(RouteReplacementStep::IngressFirewall)
            ) {
                return $this->cleanup(
                    $replacement,
                    $route,
                    $this->eligibleTargets($route, allowRetiring: true, allowGenerated: $allowGenerated),
                );
            }
        }

        $this->assertTargetsUnchanged($route, $expectedTargetIds);

        $placementChanged = $placement instanceof RoutePlacement
            && ($placement->nodeId !== $route->node_id || $placement->clusterId !== $route->cluster_id);
        $placementRetry = $placement instanceof RoutePlacement
            && $route->domain === $domain
            && $route->replaced_by_route_id === null
            && $this->forwardRank($route->replacement_step)
                >= $this->forwardRank(RouteReplacementStep::DatabaseCutover);

        if ($route->domain === $domain && $route->replaced_by_route_id === null && ! $placementChanged && ! $placementRetry) {
            if (app(CommandDeadline::class)->isBounded() && $placement?->clusterId !== null) {
                $this->reconcileLivePlacement($route, $allowGenerated);
            }

            return $route;
        }

        $targets = $this->eligibleTargets(
            $route,
            allowRetiring: $route->status === RouteStatus::Retiring,
            publication: $publication ?? $route->publication,
            allowGenerated: $allowGenerated,
        );

        if ($placement instanceof RoutePlacement && $route->domain === $domain && $route->replaced_by_route_id === null) {
            return $this->convergePlacement($route, $placement, $targets);
        }

        if (
            $route->replaced_by_route_id === null
            && $route->replacement_step !== null
            && $route->domain !== $domain
        ) {
            throw new ResourceOperationException(
                errorCode: 'route.domain_change_conflict',
                message: 'The Route already has another domain change in progress.',
                status: 409,
            );
        }

        $replacement = $this->reserve($route, $domain, $publication, $placement);

        if (
            (
                $replacement->status === RouteStatus::Activating
                || $replacement->replacement_step === RouteReplacementStep::DatabaseCutover
            )
            && (
                $replacement->publication !== RoutePublication::Public
                || $this->forwardRank($replacement->replacement_step)
                    >= $this->forwardRank(RouteReplacementStep::IngressFirewall)
            )
        ) {
            return $this->cleanup($replacement, $route->refresh(), $targets);
        }

        $failureStep = 'workload-certificate';

        try {
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::WorkloadCertificate,
                function () use ($targets, $route, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareWorkloadCertificate($instance, $route, $replacement);
                    }
                },
            );
            $failureStep = 'workload-caddy';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::WorkloadCaddy,
                function () use ($targets, $route, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareWorkloadCaddy($instance, $route, $replacement);
                    }
                },
            );
            $failureStep = 'router-certificate';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::RouterCertificate,
                function () use ($targets, $route, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareRouterCertificate($instance, $route, $replacement);
                    }
                },
            );
            $failureStep = 'firewall-policy';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::FirewallPolicy,
                function () use ($targets, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareFirewallPolicy($instance, $replacement);
                    }
                },
            );
            $failureStep = 'workload-verify';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::WorkloadVerified,
                function () use ($targets, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->verifyWorkload($instance, $replacement);
                    }
                },
            );
            $failureStep = 'router-caddy';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::RouterCaddy,
                function () use ($targets, $route, $replacement): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareRouterCaddy($instance, $route, $replacement);
                    }
                },
            );

            if ($replacement->publication === RoutePublication::Public) {
                $failureStep = 'ingress-certificate';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::IngressCertificate,
                    fn () => $this->projection->prepareIngressCertificate($replacement),
                );
                $failureStep = 'public-edge-verified';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::PublicEdgeVerified,
                    fn () => $this->projection->verifyPublicEdge($replacement),
                );
            }

            $production = array_values(array_filter(
                $targets,
                static fn (Instance $instance): bool => $instance->placedOnAppProd(),
            ));

            if ($production !== []) {
                $failureStep = 'environment-synchronization';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::EnvironmentSynchronized,
                    function () use ($production): void {
                        foreach ($production as $instance) {
                            $this->routeEnvironment->synchronizeRouteDomain(
                                $instance,
                                InstanceEnvironmentRouteDomain::Candidate,
                            );
                        }
                    },
                );
            } else {
                $failureStep = 'laravel-url';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::LaravelUrl,
                    function () use ($targets, $replacement): void {
                        foreach ($targets as $instance) {
                            if ($instance->source_is_laravel) {
                                $this->configuration->configureLaravelUrl(
                                    $instance,
                                    "https://{$replacement->domain}",
                                );
                            }
                        }
                    },
                );
            }

            $failureStep = 'dns-publication';
            $this->forwardStep(
                $replacement,
                RouteReplacementStep::DnsPublished,
                fn () => $this->projection->publishDns($route, $replacement),
            );
            $failureStep = 'database-cutover';
            $this->cutover($route, $replacement);

            if ($replacement->publication === RoutePublication::Public) {
                $failureStep = 'public-activated';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::PublicActivated,
                    function () use ($replacement): void {
                        $before = $replacement->replacement_step;
                        $replacement->update(['replacement_step' => RouteReplacementStep::PublicActivated]);

                        try {
                            $this->projection->activatePublicHandler($replacement);
                        } catch (Throwable $exception) {
                            // The activation build changed nothing, so the stored step goes back and every
                            // later build renders the Ingress Node as it last built.
                            $replacement->update(['replacement_step' => $before]);

                            throw $exception;
                        }
                    },
                );
                $failureStep = 'ingress-firewall';
                $this->forwardStep(
                    $replacement,
                    RouteReplacementStep::IngressFirewall,
                    fn () => $this->projection->prepareIngressFirewall($replacement),
                );
            }
        } catch (Throwable $exception) {
            if (app(CommandDeadline::class)->isBounded() && app(CommandDeadline::class)->causedTimeout($exception)) {
                throw $exception;
            }
            $this->recordFailure($replacement, $failureStep, $this->errorCode($exception));

            if (
                $replacement->refresh()->status === RouteStatus::Activating
                && $replacement->publication === RoutePublication::Public
                && (
                    $failureStep === 'public-activated'
                    || $this->forwardRank($replacement->replacement_step)
                        < $this->forwardRank(RouteReplacementStep::PublicActivated)
                )
            ) {
                $this->projection->rollbackPublicEdge($replacement);
            }

            $this->failBeforeCutover($replacement, $targets);

            throw $exception;
        }

        return $this->cleanup($replacement->refresh(), $route->refresh(), $targets);
    }

    private function reconcileLivePlacement(Route $route, bool $allowGenerated): void
    {
        foreach ($this->eligibleTargets($route, allowGenerated: $allowGenerated) as $instance) {
            $this->projection->prepareCleanup($instance, $route);
            $this->projection->prepareFirewallPolicy($instance, $route);
            $this->projection->prepareWorkloadCaddy($instance, $route, $route);
            $this->projection->verifyWorkload($instance, $route);
            $this->projection->prepareRouterCaddy($instance, $route, $route);
        }
    }

    /** @param list<int> $expectedTargetIds */
    private function assertTargetsUnchanged(Route $route, array $expectedTargetIds): void
    {
        $currentTargetIds = $route
            ->targets
            ->pluck('instance_id')
            ->map(static fn (mixed $id): int => StoredInteger::from($id))
            ->sort()
            ->values()
            ->all();
        $expectedSorted = $expectedTargetIds;
        sort($expectedSorted);

        if ($currentTargetIds !== $expectedSorted) {
            throw new ResourceOperationException(
                errorCode: 'env.owner_changed',
                message: 'The Instance environment owner changed during the operation.',
                status: 409,
            );
        }
    }

    /** @return list<Instance> */
    private function eligibleTargets(
        Route $route,
        bool $allowRetiring = false,
        ?RoutePublication $publication = null,
        bool $allowGenerated = false,
    ): array {
        $targets = array_values($route->targets
            ->map(static fn (RouteTarget $row): Instance => $row->instance)
            ->all());

        if ($targets === []) {
            app(RouteReconciliationGuard::class)->refuse();
        }

        $environments = array_values(array_unique(array_map(
            static fn (Instance $instance): string => $instance->defaultAppEnv(),
            $targets,
        )));

        $statusAllowed = $route->status === RouteStatus::Active
            || ($allowRetiring && $route->status === RouteStatus::Retiring);

        $effectivePublication = $publication ?? $route->publication;
        $generatedTldChange = $allowGenerated
            && $route->provenance === RouteProvenance::Generated
            && $effectivePublication === RoutePublication::Private
            && count($targets) === 1;

        if (
            ! $statusAllowed
            || (
                ! $generatedTldChange
                && $route->provenance !== RouteProvenance::Explicit
            )
            || ($effectivePublication === RoutePublication::Public && $environments !== ['production'])
            || array_diff($environments, ['development', 'production']) !== []
            || (count($targets) > 1 && $environments !== ['production'])
        ) {
            app(RouteReconciliationGuard::class)->refuse();
        }

        foreach ($targets as $target) {
            if ($target->status !== InstanceState::Active) {
                app(RouteReconciliationGuard::class)->refuse();
            }

            if ($target->source_is_laravel === null) {
                new InstanceSourceProfileGuard()->refuseMissing();
            }
        }

        return $targets;
    }

    private function reserve(
        Route $route,
        string $domain,
        ?RoutePublication $publication = null,
        ?RoutePlacement $placement = null,
    ): Route {
        $reserved = DB::transaction(function () use ($route, $domain, $publication, $placement): Route {
            $locked = Route::query()->with('targets')->lockForUpdate()->findOrFail($route->id);

            if ($locked->replaced_by_route_id !== null) {
                $existing = Route::query()->lockForUpdate()->findOrFail($locked->replaced_by_route_id);

                if ($existing->domain !== $domain) {
                    throw new ResourceOperationException(
                        errorCode: 'route.domain_change_conflict',
                        message: 'The Route already has another domain change in progress.',
                        status: 409,
                    );
                }

                if (
                    $publication instanceof RoutePublication
                    && $existing->publication !== $publication
                ) {
                    throw new ResourceOperationException(
                        errorCode: 'route.domain_change_conflict',
                        message: 'The Route already has another domain change in progress.',
                        status: 409,
                    );
                }

                // A failed replacement has withdrawn its sites and may have removed their
                // certificates, so the identical request restarts it from its first step.
                if ($existing->status === RouteStatus::Failed) {
                    $existing->update([
                        'status' => RouteStatus::Pending,
                        'failed_step' => null,
                        'error_code' => null,
                        'replacement_step' => RouteReplacementStep::Reserved,
                    ]);
                }

                return $existing->refresh()->load('targets');
            }

            $occupied = Route::query()
                ->whereKeyNot($locked->id)
                ->where('domain', $domain)
                ->exists();

            if ($occupied) {
                throw new ResourceOperationException(
                    errorCode: 'route.domain_conflict',
                    message: 'The Route domain is already owned.',
                    status: 409,
                );
            }

            $replacement = Route::query()->create([
                'project_id' => $locked->project_id,
                'node_id' => $placement instanceof RoutePlacement ? $placement->nodeId : $locked->node_id,
                'cluster_id' => $placement instanceof RoutePlacement ? $placement->clusterId : $locked->cluster_id,
                'generation_basis_node_id' => $locked->generation_basis_node_id,
                'domain' => $domain,
                'provenance' => $locked->provenance,
                'publication' => $publication ?? $locked->publication,
                'status' => RouteStatus::Pending,
                'replaces_route_id' => $locked->id,
                'replacement_step' => RouteReplacementStep::Reserved,
            ]);

            $locked->update(['replaced_by_route_id' => $replacement->id]);

            foreach ($locked->targets as $target) {
                $replacement->targets()->create([
                    'instance_id' => $target->instance_id,
                    'position' => $target->position,
                ]);
            }

            return $replacement->refresh()->load(['targets', 'cluster.routerAssignment.node']);
        });

        return $reserved;
    }

    private function forwardStep(Route $route, RouteReplacementStep $step, callable $operation): void
    {
        if ($this->forwardRank($route->replacement_step) >= $this->forwardRank($step)) {
            return;
        }

        $operation();
        $this->checkpoint($route, $step);
    }

    /** @param list<Instance> $targets */
    private function convergePlacement(Route $route, RoutePlacement $placement, array $targets): Route
    {
        $retired = $this->candidateWithPlacement($route, new RoutePlacement(
            nodeId: $route->node_id,
            clusterId: $route->cluster_id,
            effectiveTld: null,
        ));
        $candidate = $this->candidateWithPlacement($route, $placement);

        if ($route->replacement_step === null) {
            $this->checkpoint($route, RouteReplacementStep::Reserved);
        }

        if (
            $route->node_id === $placement->nodeId
            && $route->cluster_id === $placement->clusterId
            && $this->forwardRank($route->replacement_step)
                >= $this->forwardRank(RouteReplacementStep::DatabaseCutover)
        ) {
            return $this->cleanupPlacement($route, $candidate, $targets);
        }

        $failureStep = 'workload-certificate';

        try {
            $this->forwardStep(
                $route,
                RouteReplacementStep::WorkloadCertificate,
                function () use ($targets, $route, $candidate): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareWorkloadCertificate($instance, $route, $candidate);
                    }
                },
            );
            $failureStep = 'workload-caddy';
            $this->forwardStep(
                $route,
                RouteReplacementStep::WorkloadCaddy,
                function () use ($targets, $route, $candidate, $placement): void {
                    // The candidate placement is stored before any build renders it.
                    $this->storeTransition($route, $placement->nodeId, $placement->clusterId);

                    foreach ($targets as $instance) {
                        $this->projection->prepareWorkloadCaddy($instance, $route, $candidate);
                    }
                },
            );
            $failureStep = 'router-certificate';
            $this->forwardStep(
                $route,
                RouteReplacementStep::RouterCertificate,
                function () use ($targets, $route, $candidate): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareRouterCertificate($instance, $route, $candidate);
                    }
                },
            );
            $failureStep = 'firewall-policy';
            $this->forwardStep(
                $route,
                RouteReplacementStep::FirewallPolicy,
                function () use ($targets, $candidate): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareFirewallPolicy($instance, $candidate);
                    }
                },
            );
            $failureStep = 'workload-verify';
            $this->forwardStep(
                $route,
                RouteReplacementStep::WorkloadVerified,
                function () use ($targets, $candidate): void {
                    foreach ($targets as $instance) {
                        $this->projection->verifyWorkload($instance, $candidate);
                    }
                },
            );
            $failureStep = 'router-caddy';
            $this->forwardStep(
                $route,
                RouteReplacementStep::RouterCaddy,
                function () use ($targets, $route, $candidate): void {
                    foreach ($targets as $instance) {
                        $this->projection->prepareRouterCaddy($instance, $route, $candidate);
                    }
                },
            );

            $production = array_values(array_filter(
                $targets,
                static fn (Instance $instance): bool => $instance->placedOnAppProd(),
            ));

            if ($production !== []) {
                $failureStep = 'environment-synchronization';
                $this->forwardStep(
                    $route,
                    RouteReplacementStep::EnvironmentSynchronized,
                    function () use ($production): void {
                        foreach ($production as $instance) {
                            $this->routeEnvironment->synchronizeRouteDomain(
                                $instance,
                                InstanceEnvironmentRouteDomain::Candidate,
                            );
                        }
                    },
                );
            } else {
                $failureStep = 'laravel-url';
                $this->forwardStep(
                    $route,
                    RouteReplacementStep::LaravelUrl,
                    function () use ($targets, $candidate): void {
                        foreach ($targets as $instance) {
                            if ($instance->source_is_laravel) {
                                $this->configuration->configureLaravelUrl(
                                    $instance,
                                    "https://{$candidate->domain}",
                                );
                            }
                        }
                    },
                );
            }

            $failureStep = 'dns-publication';
            $this->forwardStep(
                $route,
                RouteReplacementStep::DnsPublished,
                fn () => $this->projection->publishDns($route, $candidate),
            );
            $failureStep = 'database-cutover';
            $this->cutoverPlacement($route, $placement);
        } catch (Throwable $exception) {
            if (app(CommandDeadline::class)->isBounded() && app(CommandDeadline::class)->causedTimeout($exception)) {
                throw $exception;
            }
            $this->recordFailure($route, $failureStep, $this->errorCode($exception));

            if (
                $this->forwardRank($route->refresh()->replacement_step)
                    < $this->forwardRank(RouteReplacementStep::DatabaseCutover)
            ) {
                $this->failBeforeCutoverPlacement($route, $retired, $candidate, $targets, $exception);
            }

            throw $exception;
        }

        return $this->cleanupPlacement(
            $route->refresh(),
            $this->candidateWithPlacement($route->refresh(), $placement),
            $targets,
        );
    }

    private function candidateWithPlacement(Route $route, RoutePlacement $placement): Route
    {
        // The candidate keeps the Route's id, so the certificate scopes it names are the Route's own.
        $candidate = $route->newInstance([], true);
        $candidate->setRawAttributes($route->getAttributes(), true);
        $candidate->node_id = $placement->nodeId;
        $candidate->cluster_id = $placement->clusterId;
        $candidate->setRelation('targets', $route->targets);

        if ($placement->clusterId === null) {
            $candidate->setRelation('cluster', null);

            return $candidate;
        }

        $candidate->setRelation(
            'cluster',
            Cluster::query()->with('routerAssignment.node')->find($placement->clusterId),
        );

        return $candidate;
    }

    /**
     * At cutover the Route takes the candidate placement and the transition columns take the old
     * one, because private DNS pointed at the old placement and clients can hold that answer.
     */
    private function cutoverPlacement(Route $route, RoutePlacement $placement): void
    {
        DB::transaction(function () use ($route, $placement): void {
            $locked = Route::query()->lockForUpdate()->findOrFail($route->id);
            $locked->update([
                'transition_node_id' => $locked->node_id,
                'transition_cluster_id' => $locked->cluster_id,
                'transition_dns_moved_at' => null,
                'node_id' => $placement->nodeId,
                'cluster_id' => $placement->clusterId,
                'replacement_step' => RouteReplacementStep::DatabaseCutover,
                'failed_step' => null,
                'error_code' => null,
            ]);
            $route->setRawAttributes($locked->refresh()->getAttributes(), true);
        });
    }

    /** The grace period before a withdrawal counts from the latest DNS move of the Route. */
    private function recordDnsMoved(Route $route): void
    {
        Route::query()->whereKey($route->id)->update(['transition_dns_moved_at' => now()]);
    }

    private function storeTransition(Route $route, ?int $nodeId, ?int $clusterId): void
    {
        DB::transaction(function () use ($route, $nodeId, $clusterId): void {
            $locked = Route::query()->lockForUpdate()->findOrFail($route->id);
            $locked->update([
                'transition_node_id' => $nodeId,
                'transition_cluster_id' => $clusterId,
                'transition_dns_moved_at' => null,
            ]);
            $route->setRawAttributes($locked->refresh()->getAttributes(), true);
        });
    }

    /**
     * Cleanup issues the live certificates for the current placement and publishes private DNS,
     * which now answers with the current placement. `execute()` then waits outside the owners
     * until cached answers for the old placement can have expired, and `withdrawPlacement()`
     * withdraws it. A failure before the `cleanup` step keeps both placements serving. The
     * transition columns stay until the end, so a retry still knows the old placement.
     *
     * @param  list<Instance>  $targets
     */
    private function cleanupPlacement(Route $route, Route $candidate, array $targets): Route
    {
        if ($route->replacement_step === RouteReplacementStep::Cleanup) {
            return $this->withdrawPlacement($route, $candidate, $targets);
        }

        if (app(CommandDeadline::class)->isBounded() && $route->transition_dns_moved_at !== null) {
            throw new PlacementWithdrawalPending($route->id);
        }

        try {
            foreach ($targets as $instance) {
                $this->projection->prepareCleanup($instance, $route);
            }

            // Private DNS moves to the current placement before the old one stops serving.
            $this->projection->publishDns($route, $candidate);
            $this->recordDnsMoved($route);
        } catch (Throwable $exception) {
            $this->recordFailure($route, 'cleanup', $this->errorCode($exception));

            throw $exception;
        }

        throw new PlacementWithdrawalPending($route->id);
    }

    /**
     * Stores the `cleanup` step so builds render the live scopes and no second placement, builds,
     * and removes the staging and old certificates. It clears the transition columns last.
     *
     * @param  list<Instance>  $targets
     */
    private function withdrawPlacement(Route $route, Route $candidate, array $targets): Route
    {
        try {
            if ($route->replacement_step !== RouteReplacementStep::Cleanup) {
                $this->checkpoint($route, RouteReplacementStep::Cleanup);
            }

            foreach ($targets as $instance) {
                $this->projection->cleanup($instance, $route);

                if ($instance->placedOnAppProd()) {
                    $this->routeEnvironment->synchronizeRouteDomain(
                        $instance,
                        InstanceEnvironmentRouteDomain::Candidate,
                    );
                } elseif ($instance->source_is_laravel) {
                    $this->configuration->configureLaravelUrl(
                        $instance,
                        "https://{$candidate->domain}",
                    );
                }

                $this->projection->verifyWorkload($instance, $candidate);
            }

            DB::transaction(function () use ($route): void {
                $locked = Route::query()->lockForUpdate()->findOrFail($route->id);
                $locked->update([
                    'transition_node_id' => null,
                    'transition_cluster_id' => null,
                    'transition_dns_moved_at' => null,
                    'replacement_step' => $locked->publication === RoutePublication::Public
                        ? RouteReplacementStep::IngressFirewall
                        : null,
                    'failed_step' => null,
                    'error_code' => null,
                ]);
                $route->setRawAttributes($locked->refresh()->getAttributes(), true);
            });
        } catch (Throwable $exception) {
            $this->recordFailure($route, 'cleanup', $this->errorCode($exception));

            throw $exception;
        }

        return $route->refresh()->load('targets');
    }

    /**
     * A restore stops rendering the candidate placement, builds every Node that served it, and
     * then removes its certificates. From `router-caddy` on, private DNS can have answered Cluster
     * members with the candidate, so the restore first publishes DNS for the current placement,
     * and `execute()` waits outside the owners for those answers to expire before the
     * withdrawal. When that publication fails, both placements keep serving until a retry.
     *
     * @param  list<Instance>  $targets
     */
    private function failBeforeCutoverPlacement(
        Route $route,
        Route $retired,
        Route $candidate,
        array $targets,
        Throwable $failure,
    ): void {
        if ($this->forwardRank($route->replacement_step) >= $this->forwardRank(RouteReplacementStep::RouterCaddy)) {
            try {
                $this->projection->rollbackDns($route);
            } catch (Throwable) {
                return;
            }

            $this->recordDnsMoved($route);

            throw new PlacementWithdrawalPending($route->id, $failure);
        }

        $this->withdrawCandidatePlacement($route, $retired, $candidate, $targets);
    }

    /** @param list<Instance> $targets */
    private function withdrawCandidatePlacement(Route $route, Route $retired, Route $candidate, array $targets): void
    {
        // The rollback removes the candidate certificates, so a retry restarts from the first step.
        Route::query()
            ->whereKey($route->id)
            ->update([
                'replacement_step' => RouteReplacementStep::Reserved->value,
                'transition_node_id' => null,
                'transition_cluster_id' => null,
                'transition_dns_moved_at' => null,
            ]);
        $route->refresh();

        try {
            foreach ($targets as $instance) {
                $this->projection->rollbackCaddy($instance, $route);
                $this->projection->rollbackCaddy($instance, $candidate);
            }

            foreach ($targets as $instance) {
                $this->projection->rollbackCertificates($instance, $candidate);

                if ($instance->placedOnAppProd()) {
                    $this->routeEnvironment->synchronizeRouteDomain(
                        $instance,
                        InstanceEnvironmentRouteDomain::Authoritative,
                    );
                } elseif ($instance->source_is_laravel) {
                    $this->configuration->configureLaravelUrl(
                        $instance,
                        "https://{$retired->domain}",
                    );
                }
            }

            $this->projection->rollbackDns($route);
        } catch (Throwable) {
        }
    }

    private function cutover(Route $current, Route $replacement): void
    {
        DB::transaction(function () use ($current, $replacement): void {
            $lockedCurrent = Route::query()->lockForUpdate()->findOrFail($current->id);
            $lockedReplacement = Route::query()->lockForUpdate()->findOrFail($replacement->id);

            if (
                $lockedCurrent->replaced_by_route_id !== $lockedReplacement->id
                || $lockedReplacement->replaces_route_id !== $lockedCurrent->id
            ) {
                throw new ResourceOperationException(
                    errorCode: 'route.domain_change_conflict',
                    message: 'The Route domain change evidence changed during convergence.',
                    status: 409,
                );
            }

            $lockedCurrent->update(['status' => RouteStatus::Retiring]);
            $lockedReplacement->update([
                'status' => RouteStatus::Activating,
                'replacement_step' => RouteReplacementStep::DatabaseCutover,
                'failed_step' => null,
                'error_code' => null,
            ]);
            $current->setRawAttributes($lockedCurrent->refresh()->getAttributes(), true);
            $replacement->setRawAttributes($lockedReplacement->refresh()->getAttributes(), true);
        });
    }

    /**
     * Cleanup issues the live certificates for the replacement, stores the `cleanup` step so builds
     * render the live scopes, and then builds and removes the staging certificates.
     *
     * @param  list<Instance>  $targets
     */
    private function cleanup(Route $replacement, Route $current, array $targets): Route
    {
        try {
            if ($replacement->replacement_step !== RouteReplacementStep::Cleanup) {
                foreach ($targets as $instance) {
                    $this->projection->prepareCleanup($instance, $replacement);
                }

                $this->checkpoint($replacement, RouteReplacementStep::Cleanup);
            }

            foreach ($targets as $instance) {
                // The replacement is authoritative from cutover on, so the live certificate and the
                // staging scopes are named after it, not after the Route being retired.
                $this->projection->cleanup($instance, $replacement);

                if ($instance->placedOnAppProd()) {
                    $this->routeEnvironment->synchronizeRouteDomain(
                        $instance,
                        InstanceEnvironmentRouteDomain::Candidate,
                    );
                } elseif ($instance->source_is_laravel) {
                    $this->configuration->configureLaravelUrl(
                        $instance,
                        "https://{$replacement->domain}",
                    );
                }

                $this->projection->verifyWorkload($instance, $replacement);
            }

            DB::transaction(function () use ($replacement, $current): void {
                $lockedCurrent = Route::query()->lockForUpdate()->findOrFail($current->id);
                $lockedReplacement = Route::query()->lockForUpdate()->findOrFail($replacement->id);
                $lockedCurrent->targets()->delete();
                $lockedCurrent->delete();
                $lockedReplacement->update([
                    'status' => RouteStatus::Active,
                    'replaces_route_id' => null,
                    'replacement_step' => $lockedReplacement->publication === RoutePublication::Public
                        ? RouteReplacementStep::IngressFirewall
                        : null,
                    'failed_step' => null,
                    'error_code' => null,
                ]);
            });
        } catch (Throwable $exception) {
            $this->recordFailure($replacement, 'cleanup', $this->errorCode($exception));

            throw $exception;
        }

        return $replacement->refresh()->load('targets');
    }

    /**
     * A failure before cutover withdraws the replacement. When the withdrawal fails too, the
     * replacement stays `failed` and the original error is reported.
     *
     * @param  list<Instance>  $targets
     */
    private function failBeforeCutover(Route $replacement, array $targets): void
    {
        $replacement->refresh();

        if ($replacement->status === RouteStatus::Activating) {
            return;
        }

        try {
            $this->withdrawBeforeCutover($replacement, $targets);
        } catch (Throwable) {
        }
    }

    /**
     * Abandons a domain change whose replacement never cut over, as `route:destroy` on the
     * replacement, Instance removal, and a Project update rollback do. The replaced Route and its
     * targets stay authoritative ([Remove a replacement that never activated](/reference/routes#remove-a-replacement-that-never-activated)).
     *
     * @param  list<RouteRemovalNode>  $skipped
     * @param  (Closure(RouteRemovalStep): void)|null  $beforeStep
     */
    public function withdrawReplacement(Route $replacement, array $skipped = [], ?Closure $beforeStep = null): Route
    {
        $targetIds = $this->targetIds($replacement);

        return $this->owned($targetIds, function () use ($replacement, $targetIds, $skipped, $beforeStep): Route {
            $locked = Route::query()
                ->with(['targets.instance.project', 'targets.instance.node', 'cluster.routerAssignment.node'])
                ->findOrFail($replacement->id);

            if (! $locked->isUnactivatedReplacement()) {
                app(RouteReconciliationGuard::class)->refuse();
            }

            $this->assertTargetsUnchanged($locked, $targetIds);
            $targets = array_values($locked->targets
                ->sortBy('position')
                ->map(static fn (RouteTarget $row): Instance => $row->instance)
                ->all());
            $this->withdrawBeforeCutover($locked, $targets, $skipped, $beforeStep);

            return $locked;
        });
    }

    /**
     * Stored state changes first: a failed replacement renders no site, so the Caddy publications
     * below withdraw the candidate before its certificates are removed. It stays failed when
     * the withdrawal cannot finish.
     *
     * @param  list<RouteRemovalNode>  $skipped
     * @param  (Closure(RouteRemovalStep): void)|null  $beforeStep
     * @param  list<Instance>  $targets
     */
    private function withdrawBeforeCutover(Route $replacement, array $targets, array $skipped = [], ?Closure $beforeStep = null): void
    {
        $old = Route::query()->find((int) $replacement->replaces_route_id);
        $skippedNodeIds = array_map(static fn (RouteRemovalNode $node): int => $node->node->id, $skipped);

        // A replacement abandoned without a failed step records the withdrawal as its step.
        Route::query()
            ->whereKey($replacement->id)
            ->update([
                'status' => RouteStatus::Failed->value,
                'failed_step' => $replacement->failed_step ?? 'withdrawal',
                'error_code' => $replacement->error_code ?? 'route.replacement_withdrawn',
            ]);

        $beforeStep?->__invoke(RouteRemovalStep::Caddy);
        foreach ($targets as $instance) {
            $this->projection->rollbackCaddy($instance, $replacement, $skippedNodeIds);
        }

        foreach ($targets as $instance) {
            $beforeStep?->__invoke(RouteRemovalStep::Certificates);
            $this->projection->rollbackCertificates($instance, $replacement, $skippedNodeIds);

            if (in_array($instance->node_id, $skippedNodeIds, true)) {
                continue;
            }
            $beforeStep?->__invoke(RouteRemovalStep::Php);
            if ($instance->placedOnAppProd()) {
                $this->routeEnvironment->synchronizeRouteDomain(
                    $instance,
                    InstanceEnvironmentRouteDomain::Authoritative,
                );
            } elseif ($instance->source_is_laravel && $old instanceof Route) {
                $this->configuration->configureLaravelUrl(
                    $instance,
                    "https://{$old->domain}",
                );
            }
        }

        $beforeStep?->__invoke(RouteRemovalStep::Dns);
        $this->projection->rollbackDns($replacement);

        if ($replacement->publication === RoutePublication::Public) {
            $beforeStep?->__invoke(RouteRemovalStep::Caddy);
            $this->projection->rollbackPublicEdge($replacement, $skippedNodeIds);
        }

        $beforeStep?->__invoke(RouteRemovalStep::Record);
        DB::transaction(function () use ($replacement, $skipped): void {
            $locked = Route::query()->lockForUpdate()->findOrFail($replacement->id);
            Route::query()
                ->whereKey((int) $locked->replaces_route_id)
                ->where('replaced_by_route_id', $locked->id)
                ->update(['replaced_by_route_id' => null]);
            $locked->targets()->delete();
            $locked->delete();
            foreach ($skipped as $node) {
                RouteRemovalResidue::query()->updateOrCreate(
                    ['node_id' => $node->node->id, 'route_id' => $locked->id],
                    [
                        'domain' => $locked->domain,
                        'steps' => array_map(static fn (RouteRemovalStep $step): string => $step->value, $node->steps),
                    ],
                );
            }
        });
    }

    private function checkpoint(Route $route, RouteReplacementStep $step): void
    {
        DB::transaction(function () use ($route, $step): void {
            $locked = Route::query()->lockForUpdate()->findOrFail($route->id);
            $locked->update([
                'replacement_step' => $step,
                'failed_step' => null,
                'error_code' => null,
            ]);
            $route->setRawAttributes($locked->refresh()->getAttributes(), true);
        });
    }

    private function recordFailure(Route $route, string $step, string $errorCode): void
    {
        Route::query()
            ->whereKey($route->id)
            ->update([
                'failed_step' => $step,
                'error_code' => $errorCode,
            ]);
        $route->refresh();
    }

    private function errorCode(Throwable $exception): string
    {
        return property_exists($exception, 'errorCode') && is_string($exception->errorCode)
            ? $exception->errorCode
            : 'route.domain_change_failed';
    }

    private function forwardRank(?RouteReplacementStep $step): int
    {
        return $step?->rank() ?? -1;
    }
}
