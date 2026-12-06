<?php

declare(strict_types=1);

namespace App\Infrastructure\AppDev;

use App\Domain\Analytics\AnalyticsTrackingUpstream;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\ContainerProcesses;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\Power\InstancePower;
use App\Domain\Routes\ClusterRouterTransition;
use App\Domain\Routes\CustomProxyProcessListener;
use App\Domain\Routes\CustomProxyUpstream;
use App\Domain\Routes\ManagedTlsProxyUpstream;
use App\Domain\Routes\PublicRouteEligibility;
use App\Domain\Routes\RouteCertificateStaging;
use App\Domain\Routes\RoutePreparedWorkloads;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RoutePublicationSites;
use App\Domain\Routes\RouteRenderContext;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteWebRoot;
use App\Infrastructure\Routes\IngressSiteRepository;
use App\Models\Instance;
use App\Models\InstanceRemovalMember;
use App\Models\InstanceRuntime;
use App\Models\InstanceTransfer;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use App\Models\RouteTarget;
use App\Models\WebSocketAppTarget;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\DB;

final readonly class DevelopmentSiteRepository
{
    public function __construct(
        private PublicRouteEligibility $eligibility = new PublicRouteEligibility,
        private IngressSiteRepository $ingressSites = new IngressSiteRepository,
        private ClusterRouterTransition $routerTransitions = new ClusterRouterTransition,
    ) {}

    /**
     * Every site on the Node, read from stored state only, so any converge on the Node renders the
     * same sites.
     *
     * @return Collection<int, DevelopmentSite>
     */
    public function forNode(Node $node): Collection
    {
        return app(RoutePublicationSites::class)->current()?->where('nodeId', $node->id)->values() ?? $this->sites($node);
    }

    /** @return Collection<int, DevelopmentSite> */
    public function confirmedTrackingCaddySites(Node $node): Collection
    {
        $routes = Route::query()
            ->whereIn('id', DB::table('analytics_confirmed_caddy')->select('route_id')->where('node_id', $node->id))
            ->where('sites_published', false)->where('status', '!=', RouteStatus::Retiring)
            ->orderBy('id')->get();

        return $routes->flatMap(function (Route $route) use ($node): array {
            $route->sites_published = true;

            return array_values(array_filter($this->routeSites($route), static fn (DevelopmentSite $site): bool => $site->nodeId === $node->id));
        });
    }

    /** Resource paths for preparing an admitted workload, before its site is published. */
    public function workloadSite(Instance $instance, Route $route): DevelopmentSite
    {
        app(ContainerProcesses::class)->loadForSites(collect([$instance]), refresh: true);

        return $this->instanceSite($instance, $route);
    }

    /** @return Collection<int, DevelopmentSite> */
    public function all(): Collection
    {
        return app(RoutePublicationSites::class)->current() ?? $this->renderAll();
    }

    /** Rebuild the complete catalog in the current identity scope, without an outer snapshot.
     * @return Collection<int, DevelopmentSite>
     */
    public function renderAll(): Collection
    {
        return $this->sites(null);
    }

    /** Render an admitted prospective Project Route through the same site policy as stored Routes.
     * @return list<DevelopmentSite>
     */
    public function projectSites(Route $route): array
    {
        app(ContainerProcesses::class)->loadForSites($route->targets->map(static fn (RouteTarget $target): Instance => $target->instance), refresh: true);

        return array_values($this->withWebSockets($this->withoutDuplicateSecondarySites(
            collect($this->projectSitesWithRouters($route, $this->routerTransitions->secondRouters())),
        ))->all());
    }

    /** Render one admitted Route through its owning site policy.
     * @return list<DevelopmentSite>
     */
    public function routeSites(Route $route): array
    {
        app(ContainerProcesses::class)->loadForSites($route->targets->map(static fn (RouteTarget $target): Instance => $target->instance), refresh: true);

        return array_values($this->withWebSockets($this->withoutDuplicateSecondarySites(
            collect($this->routeSitesWithRouters($route, $this->routerTransitions->secondRouters())),
        ))->all());
    }

    /** @param array<int,list<Node>> $secondRouters
     * @return list<DevelopmentSite>
     */
    private function routeSitesWithRouters(Route $route, array $secondRouters): array
    {
        if ($route->isCustomProxy()) {
            $site = $this->customProxySite($route);

            return $site instanceof DevelopmentSite ? [$site] : [];
        }
        if (! $route->isAnalyticsTracking()) {
            return $this->projectSitesWithRouters($route, $secondRouters);
        }
        $router = $route->cluster?->routerAssignment?->node;
        $sites = [...$this->analyticsTrackingSites($route, $route->cluster_id === null ? $route->node : $router),
            ...$this->analyticsTrackingTransitionSites($route)];
        foreach (($route->cluster_id === null ? [] : ($secondRouters[$route->cluster_id] ?? [])) as $secondRouter) {
            array_push($sites, ...$this->routerScopeSites($route, $secondRouter,
                $this->analyticsTrackingSites($route, $secondRouter, includeIngress: false)));
        }

        return $sites;
    }

    /** @param array<int,list<Node>> $secondRouters
     * @return list<DevelopmentSite>
     */
    private function projectSitesWithRouters(Route $route, array $secondRouters): array
    {
        $router = $route->cluster?->routerAssignment?->node;
        $sites = $this->projectRouteSites($route, $router,
            stagesWorkload: RouteCertificateStaging::workload($route), stagesRouter: RouteCertificateStaging::router($route));
        foreach (($route->cluster_id === null ? [] : ($secondRouters[$route->cluster_id] ?? [])) as $secondRouter) {
            array_push($sites, ...$this->routerScopeSites($route, $secondRouter, $this->projectRouteSites(
                $route, $secondRouter, stagesWorkload: RouteCertificateStaging::workload($route),
                stagesRouter: RouteCertificateStaging::router($route),
            )));
        }
        array_push($sites, ...$this->secondPlacementSites($route));
        $unavailable = $this->unavailableSite($route, $router);
        if ($unavailable instanceof DevelopmentSite) {
            $sites[] = $unavailable;
        }

        return $sites;
    }

    /** @return Collection<int, DevelopmentSite> */
    private function sites(?Node $node): Collection
    {
        $sites = collect();
        $secondRouters = $this->routerTransitions->secondRouters();

        $routeQuery = Route::query()
            ->with([
                'targets.instance.project',
                'targets.instance.node',
                'cluster.routerAssignment.node',
                'cluster.ingressAssignment.node',
                'transitionCluster.routerAssignment.node',
                'transitionNode',
                'customProxy',
                'analyticsTracking',
                'node',
            ])
            ->where(static function (Builder $query): void {
                // A pending domain change replacement renders from its stored steps. A failed
                // replacement serves nothing: its rollback marks it failed before it withdraws the
                // candidate sites and then removes their certificates.
                $query->where('sites_published', true)
                    ->orWhere(static function (Builder $query): void {
                        $query
                            ->where('status', RouteStatus::Pending->value)
                            ->whereNotNull('replaces_route_id');
                    });
            });

        if ($node instanceof Node) {
            $nodeId = $node->id;
            $secondRouterClusterIds = array_keys(array_filter(
                $secondRouters,
                static fn (array $routers): bool => collect($routers)->contains(
                    static fn (Node $router): bool => $router->id === $nodeId,
                ),
            ));
            $routeQuery->where(static function (Builder $query) use ($nodeId, $secondRouterClusterIds): void {
                $query
                    ->where('routes.node_id', $nodeId)
                    ->orWhere('routes.transition_node_id', $nodeId)
                    ->orWhereHas(
                        'targets.instance',
                        static fn (Builder $query): Builder => $query->where('node_id', $nodeId),
                    )
                    ->orWhereHas(
                        'cluster.routerAssignment',
                        static fn (Builder $query): Builder => $query->where('node_id', $nodeId),
                    )
                    ->orWhereHas(
                        'cluster.ingressAssignment',
                        static fn (Builder $query): Builder => $query->where('node_id', $nodeId),
                    )
                    ->orWhereHas(
                        'transitionCluster.routerAssignment',
                        static fn (Builder $query): Builder => $query->where('node_id', $nodeId),
                    )
                    ->orWhereExists(InstanceRemovalMember::query()->live()
                        ->selectRaw('1')
                        ->whereColumn('instance_removal_members.route_id', 'routes.id')
                        ->where('instance_removal_members.node_id', $nodeId)->toBase());

                if ($secondRouterClusterIds !== []) {
                    $query->orWhereIn('routes.cluster_id', $secondRouterClusterIds);
                }
            });
        }

        // Keep the original live certificate through DNS grace. Cleanup switches the candidate
        // to live scopes only after the original sites have left the fresh render.
        $routeQuery->where(static function (Builder $query): void {
            $query->where('status', '!=', RouteStatus::Retiring->value)
                ->orWhere(static fn (Builder $query): Builder => $query
                    ->where('replacement_step', RouteReplacementStep::DatabaseCutover->value)
                    ->whereHas('replacedBy', static fn (Builder $replacement): Builder => $replacement
                        ->where('replacement_step', RouteReplacementStep::DatabaseCutover->value)))
                ->orWhere(static function (Builder $query): void {
                    $query->whereNull('replaced_by_route_id')
                        ->whereNotIn('id', InstanceTransfer::query()
                            ->select('source_route_id')
                            ->whereNotNull('cutover_at')
                            ->whereColumn('source_route_id', '!=', 'destination_route_id'));
                });
        });

        $routes = $routeQuery->orderBy('id')->get();
        app(ContainerProcesses::class)->loadForSites($routes->flatMap(static fn (Route $route): Collection => $route->targets->map(static fn (RouteTarget $target): Instance => $target->instance)));
        foreach ($routes as $route) {
            $sites->push(...$this->routeSitesWithRouters($route, $secondRouters));
        }

        $preparedWorkloads = new RoutePreparedWorkloads()->sites($node?->id);
        app(ContainerProcesses::class)->loadForSites(collect($preparedWorkloads)->map(static fn (array $prepared): Instance => $prepared['instance']));
        foreach ($preparedWorkloads as $prepared) {
            $site = $this->instanceSite($prepared['instance'], $prepared['route'], domainChange: true);
            $sites = $sites->reject(static fn (DevelopmentSite $current): bool => $current->addressKey() === $site->addressKey());
            $sites->push($site);
        }

        $sites = $this->withWebSockets($sites);
        $sites = $this->withoutDuplicateSecondarySites($sites);

        if ($node instanceof Node) {
            return $sites->where('nodeId', $node->id)->values();
        }

        return $sites->values();
    }

    /** @param Collection<int,DevelopmentSite> $sites
     * @return Collection<int,DevelopmentSite>
     */
    private function withWebSockets(Collection $sites): Collection
    {
        $bindings = WebSocketAppTarget::query()->with(['route', 'webSocketApp'])->whereNotNull('route_id')->get();

        return $sites->map(static function (DevelopmentSite $site) use ($bindings): DevelopmentSite {
            $binding = $bindings->first(static fn ($target): bool => $target->route?->domain === $site->domain);

            return $binding === null ? $site : $site->withWebSocket($binding->webSocketApp->key, $binding->webSocketApp->pusherId());
        });
    }

    /**
     * The sites a Project Route renders with one Router: workload, Router, composed pool, public
     * Ingress, and the unavailable Router answer of a targetless Route.
     *
     * @return list<DevelopmentSite>
     */
    private function projectRouteSites(Route $route, ?Node $router, bool $stagesWorkload, bool $stagesRouter): array
    {
        app(ContainerProcesses::class)->loadForSites($route->targets->map(static fn (RouteTarget $target): Instance => $target->instance));
        $sites = [];
        $targets = $route
            ->targets
            ->map(static fn (RouteTarget $targetRow): Instance => $targetRow->instance)
            ->filter(
                static fn (Instance $target): bool => (
                    is_string(app(RouteRenderContext::class)->wireguardIp($target->node))
                    // A clone publishes its preview Route before its first success (instance.clone). A container clone publishes its
                    // address during its create, while it is still reserved (development-containers.md#the-address-during-the-create);
                    // the catalog holds only published Routes, and a removal admitted during the create captures the site it may meet.
                    && (in_array(
                        $target->status,
                        [InstanceState::SourceResolved, InstanceState::Active],
                        true,
                    ) || $target->cloneInProgress()
                        || ($target->status === InstanceState::Reserved && $target->runtime?->clone_source_instance_id !== null))
                ),
            )
            ->values();
        // A pending replacement answers from the staging certificates its domain change issues. Each
        // site appears only once the step that writes its certificate has completed.
        $gatesOnSteps = $route->status === RouteStatus::Pending && $route->replaces_route_id !== null;

        if ($gatesOnSteps && ! RouteCertificateStaging::reached($route, RouteReplacementStep::WorkloadCertificate)) {
            return [];
        }

        if ($gatesOnSteps && ! RouteCertificateStaging::reached($route, RouteReplacementStep::RouterCertificate)) {
            $router = null;
        }

        $ingress = $route->cluster !== null
            ? $this->eligibility->servingIngress($route->cluster)
            : null;
        $hasPublicIngress = $this->publishesIngress($route)
            && $ingress instanceof Node;
        $ingressSharesRouter = $hasPublicIngress && $router instanceof Node && $ingress->is($router);
        // Caddy serves one site for a host on the public listener, so an Ingress Node that runs a target
        // serves the public Route from that target itself, as a Node with Ingress and the Router does.
        $ingressServesTarget = $hasPublicIngress
            && $targets->contains(static fn (Instance $target): bool => $ingress->is($target->node));
        $localTargets = $router instanceof Node
            ? $targets->filter(static fn (Instance $target): bool => $router->is($target->node))
            : collect();
        $remoteTargets = $router instanceof Node
            ? $targets->filter(static fn (Instance $target): bool => ! $router->is($target->node))
            : $targets;
        $hasComposedPool = $router instanceof Node
            && is_string(app(RouteRenderContext::class)->wireguardIp($router))
            && $localTargets->isNotEmpty()
            && $remoteTargets->isNotEmpty()
            && ! $ingressSharesRouter;
        $hasRouterSite = $router instanceof Node
        && is_string(app(RouteRenderContext::class)->wireguardIp($router))
        && $remoteTargets->isNotEmpty()
        && $localTargets->isEmpty()
        && ! $ingressSharesRouter;

        foreach ($targets as $target) {
            if ($hasPublicIngress && $ingress->is($target->node)) {
                $sites[] = $this->composedPublicSite($target, $route, $ingress, $ingressSharesRouter);

                continue;
            }

            if ($hasComposedPool && $router->is($target->node)) {
                continue;
            }

            $sites[] = $this->instanceSite($target, $route, domainChange: $stagesWorkload);
        }

        if ($hasComposedPool) {
            $sites[] = $this->composedPoolSite(
                array_values($localTargets->all()),
                array_values($remoteTargets->all()),
                $route,
                $router,
                domainChange: $stagesRouter,
            );
        }

        if ($hasRouterSite) {
            $sites[] = $this->routerSite(
                array_values($remoteTargets->all()),
                $route,
                $router,
                domainChange: $stagesRouter,
                publicUpstream: $ingressServesTarget,
            );
        }

        if (
            $targets->isEmpty()
            && $router instanceof Node
            && in_array($route->status, [RouteStatus::Active, RouteStatus::Activating], true)
            && ! InstanceRemovalMember::query()
                ->where('route_id', $route->id)
                ->live()
                ->exists()
        ) {
            $sites[] = $this->unavailableRouteSite($route, $router);
        }

        if ($hasPublicIngress && ! $ingressSharesRouter && ! $ingressServesTarget) {
            $sites[] = $this->ingressSite($route, $ingress, $router);
        }

        if (
            $hasPublicIngress
            && $ingressSharesRouter
            && ! $targets->contains(static fn (Instance $target): bool => $ingress->is($target->node))
        ) {
            $sites[] = $this->publicRouterSite(array_values($targets->all()), $route, $ingress);
        }

        return $sites;
    }

    /**
     * A second Router serves only the Route's Router scope sites. The Ingress upstream and every
     * workload site follow the active Router.
     *
     * @param  list<DevelopmentSite>  $sites
     * @return list<DevelopmentSite>
     */
    private function routerScopeSites(Route $route, Node $router, array $sites): array
    {
        return array_values(array_map(
            static fn (DevelopmentSite $site): DevelopmentSite => $site->asSecondary(),
            array_filter(
                $sites,
                static fn (DevelopmentSite $site): bool => $site->nodeId === $router->id
                    && $site->scope === "route-{$route->id}-router",
            ),
        ));
    }

    /**
     * The second placement of a placement change: the candidate before `database-cutover`, which
     * answers from the staging Router scope once its certificate exists, and the old placement
     * after it, which keeps its live scopes until cleanup.
     *
     * @return list<DevelopmentSite>
     */
    private function secondPlacementSites(Route $route): array
    {
        $candidate = RouteCertificateStaging::placementCandidate($route);

        if (! $candidate && ! RouteCertificateStaging::placementCutOver($route)) {
            return [];
        }

        if ($candidate && ! RouteCertificateStaging::reached($route, RouteReplacementStep::WorkloadCertificate)) {
            return [];
        }

        $second = $route->replicate();
        $second->id = $route->id;
        $second->exists = true;
        $second->node_id = $route->transition_node_id;
        $second->cluster_id = $route->transition_cluster_id;
        $second->transition_node_id = null;
        $second->transition_cluster_id = null;
        $second->setRelation('targets', $route->targets);
        $second->setRelation('cluster', $route->transitionCluster);
        $router = $route->transitionCluster?->routerAssignment?->node;

        if ($candidate && ! RouteCertificateStaging::reached($route, RouteReplacementStep::RouterCertificate)) {
            $router = null;
        }

        $sites = $this->projectRouteSites($second, $router, stagesWorkload: $candidate, stagesRouter: $candidate);

        return array_values(array_map(
            static fn (DevelopmentSite $site): DevelopmentSite => $site->asSecondary(),
            array_filter($sites, static fn (DevelopmentSite $site): bool => ! $site->publicListener),
        ));
    }

    /**
     * The unavailable answer of an Instance removal: its targets are gone, the Route still has its
     * publication record, and an open development removal member names the departing Instance.
     */
    private function unavailableSite(Route $route, ?Node $router): ?DevelopmentSite
    {
        if ($route->targets->isNotEmpty()) {
            return null;
        }

        $member = InstanceRemovalMember::query()
            ->where('route_id', $route->id)
            ->where('environment', 'development')
            ->live()
            ->whereNull('route_cleared_at')
            ->orderBy('id')
            ->first();
        $instance = $member instanceof InstanceRemovalMember
            ? Instance::query()->with('node')->find($member->instance_id)
            : null;

        if (! $instance instanceof Instance) {
            return null;
        }

        $usesRouterProjection = $router instanceof Node && ! $router->is($instance->node);
        $node = $usesRouterProjection ? $router : $instance->node;

        return new DevelopmentSite(
            nodeId: $node->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($node) ?? '',
            scope: $usesRouterProjection ? "route-{$route->id}-router" : "app-instance-{$instance->id}",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            unavailable: true,
            clusterRouter: $usesRouterProjection,
        );
    }

    /**
     * A second placement or second Router site that renders an address the current site already
     * serves on that Node is skipped, so the Node keeps one site block for the address.
     *
     * @param  Collection<int, DevelopmentSite>  $sites
     * @return Collection<int, DevelopmentSite>
     */
    private function withoutDuplicateSecondarySites(Collection $sites): Collection
    {
        $current = $sites
            ->reject(static fn (DevelopmentSite $site): bool => $site->secondary)
            ->map(static fn (DevelopmentSite $site): string => $site->addressKey())
            ->flip();
        $seen = [];

        return $sites
            ->filter(static function (DevelopmentSite $site) use ($current, &$seen): bool {
                if (! $site->secondary) {
                    return true;
                }

                $key = $site->addressKey();

                if ($current->has($key) || isset($seen[$key])) {
                    return false;
                }

                $seen[$key] = true;

                return true;
            })
            ->values();
    }

    private function instanceSite(
        Instance $instance,
        Route $route,
        bool $domainChange = false,
    ): DevelopmentSite {
        // A container Instance is served by FrankenPHP in its container; the Node's Caddy proxies to its bridge address.
        // A row that a move into a container only reserved serves nothing yet: the checkout's site stays. A caller that renders the
        // container's site ahead of the move hands the runtime in.
        $given = $instance->relationLoaded('runtime');
        $runtime = $given ? $instance->runtime : $instance->runtime()->first();
        if ($runtime instanceof InstanceRuntime && ($given || ! InstanceMigration::pending($instance))) {
            app(ContainerProcesses::class)->loadForSites(collect([$instance]));
            $vitePort = app(ContainerProcesses::class)->vitePort($instance, $instance->processes);

            return new DevelopmentSite(
                nodeId: $instance->node_id,
                nodeAddress: app(RouteRenderContext::class)->wireguardIp($instance->node) ?? '',
                scope: "app-instance-{$instance->id}",
                checkoutPath: '',
                documentRoot: '',
                phpVersion: null,
                domain: $route->domain,
                projectSlug: $instance->project->slug,
                // A web-root site loads its own leaf, as on a checkout Instance below: the Instance's leaf names only its own Route.
                certificateScope: match (true) {
                    $domainChange => "app-instance-{$instance->id}-hostname-change",
                    $route->hasWebRoot() => "route-{$route->id}",
                    default => null,
                },
                localHttpUpstream: $runtime->bridge_address.':'.InstanceContainer::WebPort,
                devUpstream: app(InstanceContainer::class)->servesDevPorts($instance, $runtime, $route) ? $runtime->bridge_address : null,
                viteUpstream: $vitePort === null ? null : $runtime->bridge_address.':'.$vitePort,
                asleepMarker: $instance->placedOnAppDev() ? InstancePower::markerPath($instance) : null,
            );
        }
        // A development default in the old release layout serves through `current` until its next deployment converts it.
        $checkoutPath = $instance->placedOnAppProd()
            ? "{$instance->production_home}/current"
            : ($instance->development_release_layout ? $instance->checkout_path.'/current' : $instance->checkout_path);

        $webRoot = RouteWebRoot::served($route, $instance);
        // A Route with a web root has its own workload certificate, so the Instance's leaf keeps naming
        // its own Route's domain.
        $certificateScope = match (true) {
            $domainChange => "app-instance-{$instance->id}-hostname-change",
            $route->hasWebRoot() => "route-{$route->id}",
            default => null,
        };

        return new DevelopmentSite(
            nodeId: $instance->node_id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($instance->node) ?? '',
            scope: "app-instance-{$instance->id}",
            checkoutPath: $checkoutPath,
            documentRoot: $webRoot ?? '',
            phpVersion: $instance->selected_php_version,
            domain: $route->domain,
            environment: $instance->defaultAppEnv(),
            productionUser: $instance->production_user,
            productionHome: $instance->production_home,
            productionInstanceId: $instance->placedOnAppProd() ? $instance->id : null,
            projectSlug: $instance->project->slug,
            certificateScope: $certificateScope,
            undeployed: $instance->awaitsFirstProductionRelease(),
            productionPhpSocket: $instance->production_php_socket,
            vitePort: $instance->vite_port,
            poolSuffix: $route->hasWebRoot() ? RouteWebRoot::poolSuffix($instance, $webRoot) : null,
        );
    }

    /**
     * @param  list<Instance>  $instances
     * @param  bool  $publicUpstream  A target answers on the Ingress Node's public site, so the Router trusts
     *                                the Node's system roots, which hold the Orbit root, and not the Orbit
     *                                root alone.
     */
    private function routerSite(
        array $instances,
        Route $route,
        Node $router,
        bool $domainChange = false,
        bool $publicUpstream = false,
    ): DevelopmentSite {
        $addresses = collect($instances)
            ->map(static fn (Instance $instance): ?string => is_string(app(RouteRenderContext::class)->lanIp($instance->node))
                && app(RouteRenderContext::class)->lanIp($instance->node) !== ''
                    ? app(RouteRenderContext::class)->lanIp($instance->node)
                    : app(RouteRenderContext::class)->wireguardIp($instance->node))
            ->filter(static fn (?string $address): bool => is_string($address) && $address !== '')
            ->values()
            ->all();
        $addresses = array_values($addresses);

        return new DevelopmentSite(
            nodeId: $router->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($router) ?? '',
            scope: "route-{$route->id}-router",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            upstreamAddresses: $addresses,
            certificateScope: $domainChange ? "route-{$route->id}-router-hostname-change" : null,
            upstreamSystemRoots: $publicUpstream,
            clusterRouter: true,
        );
    }

    /**
     * @param  list<Instance>  $local
     * @param  list<Instance>  $remote
     */
    private function composedPoolSite(
        array $local,
        array $remote,
        Route $route,
        Node $router,
        bool $domainChange = false,
    ): DevelopmentSite {
        $addresses = collect($remote)
            ->map(static fn (Instance $instance): ?string => is_string(app(RouteRenderContext::class)->lanIp($instance->node))
                && app(RouteRenderContext::class)->lanIp($instance->node) !== ''
                    ? app(RouteRenderContext::class)->lanIp($instance->node)
                    : app(RouteRenderContext::class)->wireguardIp($instance->node))
            ->filter(static fn (?string $address): bool => is_string($address) && $address !== '')
            ->values()
            ->all();
        $addresses = array_values($addresses);
        $localInstance = $local[0];

        return new DevelopmentSite(
            nodeId: $router->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($router) ?? '',
            scope: "route-{$route->id}-router",
            checkoutPath: $localInstance->placedOnAppProd()
                ? "{$localInstance->production_home}/current"
                : ($localInstance->development_release_layout ? $localInstance->checkout_path.'/current' : ($localInstance->checkout_path ?? '')),
            documentRoot: $localInstance->root ?? $localInstance->project->root ?? '',
            phpVersion: $localInstance->selected_php_version,
            domain: $route->domain,
            upstreamAddresses: $addresses,
            environment: $localInstance->defaultAppEnv(),
            productionUser: $localInstance->production_user,
            productionHome: $localInstance->production_home,
            productionInstanceId: $localInstance->placedOnAppProd() ? $localInstance->id : null,
            projectSlug: $localInstance->project->slug,
            certificateScope: $domainChange ? "route-{$route->id}-router-hostname-change" : null,
            productionPhpSocket: $localInstance->production_php_socket,
            localUnixUpstream: 'unix//run/orbit/route-'.$route->id.'-local.sock',
            clusterRouter: true,
        );
    }

    private function unavailableRouteSite(Route $route, Node $router): DevelopmentSite
    {
        return new DevelopmentSite(
            nodeId: $router->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($router) ?? '',
            scope: "route-{$route->id}-router",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            unavailable: true,
            clusterRouter: true,
        );
    }

    private function publishesIngress(Route $route): bool
    {
        return $this->eligibility->publicEdgeIsLive($route);
    }

    private function composedPublicSite(Instance $instance, Route $route, Node $ingress, bool $clusterRouter): DevelopmentSite
    {
        $site = $this->instanceSite($instance, $route);

        return new DevelopmentSite(
            nodeId: $ingress->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($ingress) ?? '',
            scope: "route-{$route->id}-ingress",
            checkoutPath: $site->checkoutPath,
            documentRoot: $site->documentRoot,
            phpVersion: $site->phpVersion,
            domain: $route->domain,
            environment: $site->environment,
            productionUser: $site->productionUser,
            productionHome: $site->productionHome,
            productionInstanceId: $site->productionInstanceId,
            projectSlug: $site->projectSlug,
            certificateScope: "route-{$route->id}-ingress",
            productionPhpSocket: $site->productionPhpSocket,
            publicListener: true,
            preserveForwardedIdentity: true,
            clusterRouter: $clusterRouter,
        );
    }

    /** @param list<Instance> $instances */
    private function publicRouterSite(array $instances, Route $route, Node $ingress): DevelopmentSite
    {
        $router = $this->routerSite($instances, $route, $ingress);

        return new DevelopmentSite(
            nodeId: $ingress->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($ingress) ?? '',
            scope: "route-{$route->id}-ingress",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            upstreamAddresses: $router->proxyAddresses(),
            certificateScope: "route-{$route->id}-ingress",
            publicListener: true,
            preserveForwardedIdentity: true,
            clusterRouter: true,
        );
    }

    private function customProxySite(Route $route): ?DevelopmentSite
    {
        $route->loadMissing(['node', 'customProxy']);
        if ($route->publication === RoutePublication::Public) {
            if (! $this->eligibility->publicEdgeIsLive($route)) {
                return null;
            }
            $ingress = $this->ingressSites->ingressNode($route);
            $process = $route->customProxy?->process;
            if ($process === null) {
                return null;
            }
            $upstream = new CustomProxyProcessListener()->resolvePublic($process, $ingress);

            return new DevelopmentSite(
                nodeId: $ingress->id, nodeAddress: app(RouteRenderContext::class)->wireguardIp($ingress) ?? '',
                scope: "route-{$route->id}-ingress", checkoutPath: '', documentRoot: '', phpVersion: null,
                domain: $route->domain, certificateScope: "route-{$route->id}-ingress",
                publicListener: true, localHttpUpstream: $upstream->authority(),
            );
        }
        $node = $route->node;
        $proxy = $route->customProxy;

        if (
            ! $node instanceof Node
            || $proxy === null
            || ! is_string(app(RouteRenderContext::class)->wireguardIp($node))
            || app(RouteRenderContext::class)->wireguardIp($node) === ''
        ) {
            return null;
        }

        return new DevelopmentSite(
            nodeId: $node->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($node),
            scope: "route-{$route->id}",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            certificateScope: "route-{$route->id}",
            localHttpUpstream: str_starts_with($proxy->upstream, 'https://') ? null : CustomProxyUpstream::parse($proxy->upstream)->authority(),
            managedTlsUpstream: str_starts_with($proxy->upstream, 'https://') ? ManagedTlsProxyUpstream::authority($node, $proxy) : null,
        );
    }

    /**
     * A tracking host has no workload: its Router proxies Plausible's script and event paths to the
     * analytics role and the Ingress forwards the whole host to that Router. A Router that is also
     * the Ingress serves the public listener itself. The Router site is first, so private DNS
     * answers with the Router.
     *
     * @return list<DevelopmentSite>
     */
    private function analyticsTrackingSites(Route $route, ?Node $router, bool $includeIngress = true): array
    {
        $upstream = AnalyticsTrackingUpstream::current(includeConverging: true);

        // A retiring tracking host is on its way to removal and serves nothing, as its public edge
        // was withdrawn first.
        if (
            ! $route->sites_published
            || $route->status === RouteStatus::Retiring
            || $upstream === null
            || ! $router instanceof Node
            || ! is_string(app(RouteRenderContext::class)->wireguardIp($router))
            || app(RouteRenderContext::class)->wireguardIp($router) === ''
        ) {
            return [];
        }

        $ingress = $includeIngress && $route->cluster !== null && $this->publishesIngress($route)
            ? $this->eligibility->servingIngress($route->cluster)
            : null;

        if ($ingress instanceof Node && $ingress->is($router)) {
            return [new DevelopmentSite(
                nodeId: $ingress->id,
                nodeAddress: app(RouteRenderContext::class)->wireguardIp($router),
                scope: "route-{$route->id}-ingress",
                checkoutPath: '',
                documentRoot: '',
                phpVersion: null,
                domain: $route->domain,
                certificateScope: "route-{$route->id}-ingress",
                publicListener: true,
                analyticsUpstream: $upstream,
                clusterRouter: true,
            )];
        }

        $trusted = $ingress instanceof Node
            ? array_values(array_filter(
                [app(RouteRenderContext::class)->lanIp($ingress), app(RouteRenderContext::class)->wireguardIp($ingress)],
                static fn (?string $address): bool => is_string($address) && $address !== '',
            ))
            : [];
        $sites = [new DevelopmentSite(
            nodeId: $router->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($router),
            scope: "route-{$route->id}-router",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            analyticsUpstream: $upstream,
            analyticsTrustedProxies: $trusted,
            clusterRouter: $route->cluster_id !== null,
        )];

        if ($ingress instanceof Node) {
            $sites[] = $this->ingressSite($route, $ingress, $router);
        }

        return $sites;
    }

    /**
     * A tracking host that moves with its Instance Route keeps serving its second placement until
     * the move stores `cleanup` to withdraw it. Private DNS answers only with the current placement.
     *
     * @return list<DevelopmentSite>
     */
    private function analyticsTrackingTransitionSites(Route $route): array
    {
        if (! $route->hasPlacementTransition() || $route->replacement_step === RouteReplacementStep::Cleanup) {
            return [];
        }

        $host = $route->transition_cluster_id === null
            ? $route->transitionNode
            : $route->transitionCluster?->routerAssignment?->node;

        return array_map(
            static fn (DevelopmentSite $site): DevelopmentSite => $site->asSecondary(),
            $this->analyticsTrackingSites($route, $host, includeIngress: false),
        );
    }

    private function ingressSite(Route $route, Node $ingress, ?Node $router): DevelopmentSite
    {
        $artifact = $this->ingressSites->forRoute($route);
        $upstream = $router instanceof Node && ! $router->is($ingress)
            ? [$artifact->routerUpstream]
            : [];

        return new DevelopmentSite(
            nodeId: $ingress->id,
            nodeAddress: app(RouteRenderContext::class)->wireguardIp($ingress) ?? '',
            scope: "route-{$route->id}-ingress",
            checkoutPath: '',
            documentRoot: '',
            phpVersion: null,
            domain: $route->domain,
            upstreamAddresses: $upstream,
            certificateScope: $artifact->certificateScope,
            publicListener: true,
            preserveForwardedIdentity: true,
            // The Router answers with its Orbit CA site, or with its public site while an Ingress move has not yet
            // withdrawn it from the source. The Node's system roots hold the Orbit root and the public roots, so both hold.
            upstreamSystemRoots: $upstream !== [],
        );
    }
}
