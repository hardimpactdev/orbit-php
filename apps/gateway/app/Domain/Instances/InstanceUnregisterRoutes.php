<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Routes\RouteRemovalState;
use App\Domain\AppDev\DnsQuestion;
use App\Domain\AppDev\DnsRecordType;
use App\Domain\AppDev\DnsRequester;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\CaddyfileContentRead;
use App\Domain\Routes\CaddyfileGroups;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\NativeRouteRemovalIntent;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Routes\RouteWithdrawalSteps;
use App\Domain\Routes\SharedPhpPoolInput;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\AppDev\PrivateDnsAnswerCatalog;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Collection;

/** Capture the Route owners under the publication fence and bind a fresh, guarded receipt graph. */
final readonly class InstanceUnregisterRoutes
{
    public function __construct(
        private DevelopmentSiteRepository $sites,
        private NativeRoutePublicationInput $publication,
        private NativeRouteRemovalIntent $removal,
        private CaddyfileContentRead $caddy,
        private EngineBus $bus,
        private RustReceiptPlan $receipts,
        private InstanceUnregisterFirewall $firewall,
    ) {}

    /**
     * @param  list<int>  $ids
     * @param  list<string>  $complete
     * @param  array<string,mixed>|null  $saved
     * @return array{inventory:array<string,mixed>,nodes:list<int>,steps:array<string,array<string,mixed>>,groups:array<string,string>}
     */
    public function plan(Instance $instance, array $ids, string $removalId, InstanceState $sourceState, array $complete, ?array $saved, bool $legacy, bool $withdrawn): array
    {
        if ($ids === []) {
            if ($instance->routes()->exists()) {
                throw InstanceUnregisterCleanup::conflict();
            }

            return ['inventory' => [], 'nodes' => [], 'steps' => [], 'groups' => []];
        }
        $routes = Route::query()->with(['targets.instance.node', 'targets.instance.project'])->whereKey($ids)->orderBy('id')->lockForUpdate()->get();
        if ($routes->modelKeys() !== $ids || $instance->routes()->orderBy('routes.id')->pluck('routes.id')->all() !== $ids) {
            throw InstanceUnregisterCleanup::conflict();
        }
        $status = $attachments = [];
        foreach ($routes as $route) {
            $this->assertOwned($instance, $route, $saved !== null || $legacy);
            $status[$route->id] = data_get($saved, 'statuses.'.$route->id, $legacy ? RouteStatus::Active->value : $route->status->value);
            $attachments[] = array_intersect_key($route->getRawOriginal(), array_flip(['id', 'project_id', 'node_id', 'cluster_id', 'transition_node_id', 'transition_cluster_id',
                'generation_basis_node_id', 'domain', 'publication', 'replaces_route_id', 'replaced_by_route_id', 'web_root']));
            // Capture possible publication even for a failed or pending Route. A retiring row no longer describes the original render.
            $route->status = RouteStatus::from(ValidatedData::string($status[$route->id]));
            foreach ($route->targets as $target) {
                $target->instance->status = $sourceState;
            }
        }
        $capture = $this->removal->captureMany($routes);
        $domainNames = ValidatedData::stringList($routes->pluck('domain')->all());
        $domainsById = array_column($capture['routes'], 'domain', 'route_id');
        $firewallByNode = array_column($capture['nodes'], null, 'node_id');
        $desired = $this->sites->renderAll()->reject(static fn (DevelopmentSite $site): bool => in_array($site->domain, $domainNames, true))->values();
        $departing = $routes->flatMap(fn (Route $route): array => $this->sites->routeSites($route))->values();
        if ($departing->contains(static fn (DevelopmentSite $site): bool => $site->usesDedicatedPhpRuntime())) {
            // Dedicated pools belong to production accounts. A purported app-dev attachment cannot establish their ownership.
            throw InstanceUnregisterCleanup::conflict();
        }
        $before = $desired->concat($departing)->unique(static fn (DevelopmentSite $site): string => $site->addressKey())->values();

        $leaves = [];
        $serving = [];
        foreach ($capture['nodes'] as $participant) {
            if ($participant['production_instance_ids'] !== []) {
                throw InstanceUnregisterCleanup::conflict();
            }
            $node = $participant['node_id'];
            $serving[$node] = $participant['user'];
            $leaves[$node] = $participant['certificate_scopes'];
        }
        foreach ($departing as $site) {
            $serving[$site->nodeId] ??= Node::query()->findOrFail($site->nodeId)->user;
            if (! $site->publicListener) {
                $leaves[$site->nodeId][] = $site->certificateScope ?? $site->scope;
            }
        }
        $leaves = array_map(static function (array $scopes): array {
            $scopes = array_values(array_unique($scopes));
            sort($scopes);

            return $scopes;
        }, $leaves);
        ksort($serving);
        ksort($leaves);
        $dns = ValidatedData::integerList($capture['dns_node_ids']);
        $binding = ['ids' => $ids, 'statuses' => $status, 'owners' => $attachments, 'serving' => $serving, 'leaves' => $leaves, 'dns' => $dns];
        if ($saved !== null && $binding !== $saved) {
            throw InstanceUnregisterCleanup::conflict();
        }
        if ($withdrawn) {
            return ['inventory' => $binding, 'nodes' => [], 'steps' => [], 'groups' => []];
        }

        $nodes = array_values(array_filter(array_unique([...array_keys($serving), ...$dns]),
            static fn (int $node): bool => ! in_array("route-node-{$node}", $complete, true)));
        RouteWriteNodes::assertEngineNodesFree($nodes);
        $participants = Node::query()->whereKey($nodes)->where('platform', 'linux')->where('status', LifecycleStatus::Active)->orderBy('id')->get()->sortBy(
            static fn (Node $node): int => isset($serving[$node->id]) ? 1 : 0);
        if ($participants->count() !== count($nodes)) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $steps = $groups = $beforeSites = $afterSites = [];
        foreach ($participants as $node) {
            $isServing = isset($serving[$node->id]);
            $isDns = in_array($node->id, $dns, true);
            $leafScopes = $leaves[$node->id] ?? [];
            $plan = $this->planNode($node, $before, $desired, $domainNames, $leafScopes, $isServing, $isDns, $removalId);
            $steps += $plan;
            $groups["route-node-{$node->id}"] = array_key_last($plan) ?? throw InstanceUnregisterCleanup::conflict();
            if ($isServing) {
                $firewallMember = $firewallByNode[$node->id] ?? [];
                $lanDomains = array_intersect_key($domainsById, array_flip($firewallMember['lan_route_ids'] ?? []));
                $firewall = $this->firewall->plan($node, $before, $desired, $lanDomains, $firewallMember['ingress_firewall'] ?? false);
                $beforeSites += $firewall['retain'];
                $afterSites += $firewall['retire'];
                $groups["route-node-{$node->id}"] = array_key_last($firewall['retire']) ?? $groups["route-node-{$node->id}"];
            }
        }

        return ['inventory' => $binding, 'nodes' => $nodes, 'steps' => [...$beforeSites, ...$steps, ...$afterSites], 'groups' => $groups];
    }

    private function assertOwned(Instance $instance, Route $route, bool $retry): void
    {
        if ($route->project_id !== $instance->project_id || $route->targets->count() !== 1
            || $route->targets->first()?->instance_id !== $instance->id || $route->isCustomProxy() || $route->isAnalyticsTracking()
            || ($retry ? $route->status !== RouteStatus::Retiring : ! in_array($route->status, [RouteStatus::Active, RouteStatus::Pending, RouteStatus::Failed], true))) {
            throw new ResourceOperationException('instance.remove_refused', 'A Route attachment has ambiguous ownership or is not in a removable state.', 409);
        }
        app(RouteRemovalState::class)->assertNoOpenTransfer($route);
        RouteUpdateEngineFlow::assertNotFenced($route);
        if (Operation::query()->where('lock_key', OperationStore::lockKey('route', $route->id))->exists()) {
            throw new ResourceOperationException('route.publication_held', 'Another Operation owns a Route of this checkout.', 409);
        }
    }

    /**
     * @param  Collection<int,DevelopmentSite>  $before
     * @param  Collection<int,DevelopmentSite>  $after
     * @param  list<string>  $domains
     * @param  list<string>  $leaves
     * @return array<string,array<string,mixed>>
     */
    private function planNode(Node $node, Collection $before, Collection $after, array $domains, array $leaves, bool $serving, bool $dns, string $removal): array
    {
        $id = $node->id;
        $actions = ['file.read', 'config.apply', 'executor.journal.read'];
        $features = ['config.apply_native_reload'];
        if ($serving) {
            $actions = [...$actions, 'account.read', 'directory.read', 'directory.discard', 'http.probe', 'tls.ensure_csr'];
            $features = [...$features, CaddyfileContentRead::Feature];
        }
        if ($dns) {
            $actions[] = 'dns.private.query';
            $features[] = 'dns.private.query_native';
        }
        if (! $this->bus->supportsNodePlan($id, $actions, $features)) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $prior = $this->publication->snapshot($node, $before, true);
        $desired = $this->publication->snapshot($node, $after, true);
        $steps = [];
        if ($serving) {
            $steps += $this->sitesOnNode($node, $prior, $desired, $domains, $leaves, $removal);
        }
        if ($dns) {
            $steps += $this->dnsOnNode($node, ValidatedData::object($prior['dns']), ValidatedData::object($desired['dns']), $domains, $removal);
        }

        return $steps;
    }

    /**
     * @param  array<string,mixed>  $prior
     * @param  array<string,mixed>  $desired
     * @param  list<string>  $domains
     * @param  list<string>  $leaves
     * @return array<string,array<string,mixed>>
     */
    private function sitesOnNode(Node $node, array $prior, array $desired, array $domains, array $leaves, string $removal): array
    {
        $id = $node->id;
        $before = ValidatedData::string(data_get($prior, 'caddy.content'));
        $after = ValidatedData::string(data_get($desired, 'caddy.content'));
        $account = $this->read($id, ['account' => ['account.read', ['user' => $node->user]]])['account'];
        $home = ValidatedData::nullableString($account['home'] ?? null);
        if ($home === null || ! str_starts_with($home, '/') || str_contains($home, '..')
            || ! is_int($account['gid'] ?? null) || ! is_string($account['group'] ?? null)) {
            throw InstanceUnregisterCleanup::conflict();
        }
        try {
            $live = $this->caddy->read($id, hrtime(true) / 1e9 + RouteWithdrawalSteps::ContentReadSeconds);
            if ($live['content'] === null) {
                throw InstanceUnregisterCleanup::unavailable();
            }
            $rendered = CaddyfileGroups::withdraw($before, $after, $live['content'], $id);
            if (self::caddyBlocks($rendered, $id) !== self::caddyBlocks($after, $id)) {
                throw self::revisionConflict($id, RouteWithdrawalSteps::Caddyfile);
            }
        } catch (EngineStepRefusal $error) {
            if ($error->errorCode === 'owned_revision_conflict') {
                throw self::revisionConflict($id, RouteWithdrawalSteps::Caddyfile);
            }

            throw InstanceUnregisterCleanup::unavailable();
        }
        $files = [self::file(RouteWithdrawalSteps::Caddyfile, $rendered, $live['sha256'], 'caddy', '0640')];
        $validators = [['kind' => 'caddy', 'config' => RouteWithdrawalSteps::Caddyfile, 'user' => 'caddy']];
        $units = [['unit' => 'caddy.service', 'load' => 'reload']];
        $beforePools = (array) data_get($prior, 'php.configurations', []);
        $afterPools = (array) data_get($desired, 'php.configurations', []);
        $checks = [];
        foreach ($beforePools as $version => $configuration) {
            if ($configuration === ($afterPools[$version] ?? null)) {
                continue;
            }
            $path = "/etc/php/{$version}/fpm/pool.d/orbit-scopes.conf";
            $from = ValidatedData::string($configuration);
            $content = ValidatedData::string($afterPools[$version] ?? '');
            [$pool, $retired] = $this->poolFile($id, $path, $from, $content, $home, $account['gid'], $account['group']);
            if ($pool !== null) {
                $files[] = $pool;
                $validators[] = ['kind' => 'php-fpm', 'version' => (string) $version];
                // Caddy must stop using the pool before reloading PHP-FPM retires its socket.
                $units[] = ['unit' => "php{$version}-fpm.service", 'load' => 'reload'];
            }
            foreach ($retired as $index => $socket) {
                $checks["route-pool-{$id}-{$version}-{$index}"] = self::step($id, 'file.read', ['path' => $socket], ['state' => 'absent']);
            }
        }
        $steps = [
            "route-apply-{$id}" => self::step($id, 'config.apply', ['lock' => RouteWithdrawalSteps::CaddyLock,
                'recovery_dir' => self::recovery($removal, $id, 'caddy', $files),
                'files' => $files, 'validators' => $validators, 'units' => $units]),
            "route-site-{$id}" => self::step($id, 'http.probe', ['url' => RouteWithdrawalSteps::Admin,
                'budget_ms' => RouteWithdrawalSteps::AdminBudgetMs,
                'lacks' => array_map(static fn (string $domain): string => '"'.$domain.'"', $domains)]),
            ...$checks,
        ];
        $unused = array_diff($leaves, ValidatedData::stringList($desired['certificate_scopes']));
        foreach (array_values($unused) as $index => $scope) {
            if (preg_match(RouteEngineFlow::Scope, $scope) !== 1) {
                throw InstanceUnregisterCleanup::conflict();
            }
            foreach ([RouteWithdrawalSteps::Certificates, $home.'/.orbit/certificates'] as $copy => $parent) {
                $path = "{$parent}/{$scope}";
                $entry = $this->read($id, ['leaf' => ['file.read', ['path' => $path]]])['leaf'];
                if (($entry['state'] ?? null) !== 'absent') {
                    if (($entry['type'] ?? null) !== 'directory') {
                        throw self::revisionConflict($id, $path);
                    }
                    $identity = $this->read($id, ['leaf' => ['directory.read', ['path' => $path]]])['leaf'];
                    if (($identity['state'] ?? null) !== 'present') {
                        throw self::revisionConflict($id, $path);
                    }
                    $steps["route-leaf-{$id}-{$index}-{$copy}"] = self::step($id, 'directory.discard', [
                        'path' => $path, 'staging' => $path.'.withdraw-'.$removal, 'identity' => $identity['identity']]);
                }
                $steps["route-leaf-read-{$id}-{$index}-{$copy}"] = self::step($id, 'file.read', ['path' => $path], ['state' => 'absent']);
            }
        }

        return $steps;
    }

    /** @return array{array<string,mixed>|null,list<string>} */
    private function poolFile(int $node, string $path, string $before, string $after, string $home, int $gid, string $group): array
    {
        $previous = self::poolSections(str_replace(SharedPhpPoolInput::Home, $home, $before));
        $desired = self::poolSections(str_replace(SharedPhpPoolInput::Home, $home, $after));
        $retired = [];
        foreach (array_diff_key($previous, $desired) as $section) {
            if (preg_match('~^listen = (/run/php/[^/\s]+\.sock)$~m', $section, $match) === 1) {
                $retired[] = $match[1];
            }
        }
        $entry = $this->read($node, ['pool' => ['file.read', ['path' => $path]]])['pool'];
        if (($entry['state'] ?? null) === 'absent' && $desired === []) {
            return [null, $retired];
        }
        if (($entry['type'] ?? null) !== 'file' || ($entry['uid'] ?? null) !== 0 || ($entry['gid'] ?? null) !== 0) {
            throw self::revisionConflict($node, $path);
        }
        try {
            $read = $this->caddy->read($node, hrtime(true) / 1e9 + RouteWithdrawalSteps::ContentReadSeconds, $path);
        } catch (EngineStepRefusal) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        if ($read['content'] === null || $entry['sha256'] !== $read['sha256']) {
            throw self::revisionConflict($node, $path);
        }

        $live = self::poolSections($read['content']);
        $normalize = static fn (string $text): string => str_replace(
            ["\ngroup = {$gid}\n", "\ngroup = {$group}\n"], "\ngroup = ".SharedPhpPoolInput::Group."\n", $text);
        if (array_diff_key($desired, $live) !== []
            || array_any($live, static fn (string $text, string $key): bool => ! in_array($normalize($text), [$previous[$key] ?? null, $desired[$key] ?? null], true))) {
            throw self::revisionConflict($node, $path);
        }
        $keep = array_intersect_key($live, $desired);
        if (array_diff_assoc(array_map($normalize, $keep), $desired) !== []) {
            throw self::revisionConflict($node, $path);
        }
        $bytes = $keep === [] ? "\n" : implode("\n", $keep);

        return [self::file($path, $bytes, $read['sha256']), $retired];
    }

    /** @return array<string,string> */
    private static function poolSections(string $content): array
    {
        $sections = preg_split('/(?=^\[)/m', trim($content)) ?: [];
        $result = [];
        foreach ($sections as $section) {
            if ($section === '') {
                continue;
            }
            $key = strtok($section, "\n");
            if (isset($result[$key])) {
                throw InstanceUnregisterCleanup::conflict();
            }
            $result[$key] = rtrim($section)."\n";
        }

        return $result;
    }

    /**
     * @param  array<string,mixed>  $before
     * @param  array<string,mixed>  $after
     * @param  list<string>  $domains
     * @return array<string,array<string,mixed>>
     */
    private function dnsOnNode(Node $participant, array $before, array $after, array $domains, string $removal): array
    {
        $node = $participant->id;
        $files = $observed = $steps = [];
        $changed = false;
        foreach (['records' => RouteWithdrawalSteps::Records, 'catalog' => RouteWithdrawalSteps::Catalog] as $name => $path) {
            $old = ValidatedData::string($before[$name]);
            $new = ValidatedData::string($after[$name]);
            $forms = $name === 'catalog' ? [$old, $new, RouteFileGuards::canonicalCatalog($old), RouteFileGuards::canonicalCatalog($new),
                RouteFileGuards::swampCatalog($old), RouteFileGuards::swampCatalog($new)] : [$old, $new];
            $facts = $this->read($node, [$name => ['file.read', ['path' => $path]]])[$name];
            $sha = self::revision($node, $path, $facts, array_map(static fn (string $text): string => hash('sha256', $text), $forms), false);
            $files[] = self::file($path, $new, $sha);
            $observed[$name] = ['path' => $path, 'prior' => $sha, 'desired' => hash('sha256', $new)];
            $changed = $changed || ($old !== $new && $sha !== $observed[$name]['desired']);
        }
        foreach ($observed as $name => $record) {
            $steps["route-dns-read-{$node}-{$name}"] = self::step($node, 'file.read', ['path' => $record['path']],
                ['state' => 'present', 'type' => 'file', 'sha256' => $record[$changed ? 'desired' : 'prior']]);
        }
        $steps += self::dnsReadback($participant, $before, $after, $domains);
        if (! $changed) {
            return $steps;
        }

        return ["route-dns-{$node}" => self::step($node, 'config.apply', ['lock' => RouteWithdrawalSteps::DnsLock,
            'recovery_dir' => self::recovery($removal, $node, 'dns', $files), 'files' => $files,
            'validators' => [['kind' => 'dnsmasq', 'conf_file' => '/etc/dnsmasq.conf', 'conf_dir' => '/etc/dnsmasq.d',
                'skip_suffixes' => ['.dpkg-dist', '.dpkg-old', '.dpkg-new']]],
            'units' => [['unit' => 'dnsmasq.service', 'load' => 'restart'], ['unit' => 'orbit-private-dns.service', 'load' => 'restart']]]), ...$steps];
    }

    /**
     * @param  array<string,mixed>  $before
     * @param  array<string,mixed>  $after
     * @param  list<string>  $domains
     * @return array<string,array<string,mixed>>
     */
    private static function dnsReadback(Node $node, array $before, array $after, array $domains): array
    {
        $server = $node->wireguard_ip;
        if ($server === null || filter_var($server, FILTER_VALIDATE_IP) === false) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $old = self::catalog($before);
        $new = self::catalog($after);
        $steps = [];
        foreach ([...$new->suffixes, ...$new->exact] as $domain => $address) {
            if (in_array($domain, $domains, true) || filter_var($address, FILTER_VALIDATE_IP) === false
                || array_any($new->overrides, static fn (array $answers): bool => ($answers[$domain] ?? $address) !== $address)) {
                continue;
            }
            $steps["route-dns-control-{$node->id}"] = self::step($node->id, 'dns.private.query',
                ['server' => $server, 'name' => $domain, 'address' => $address], ['matches' => true]);
            break;
        }
        if ($steps === []) {
            throw InstanceUnregisterCleanup::unavailable();
        }
        $requester = DnsRequester::registered($node->id, $server);
        foreach ($domains as $index => $domain) {
            $question = new DnsQuestion($domain, DnsRecordType::A);
            $previous = $old->addressFor($question, $requester);
            $desired = $new->addressFor($question, $requester);
            if ($previous === null && $desired === null) {
                continue;
            }
            $steps["route-dns-answer-{$node->id}-{$index}"] = self::step($node->id, 'dns.private.query',
                ['server' => $server, 'name' => $domain, 'address' => $desired ?? $previous, 'forwarded_refusal' => $desired === null],
                $desired === null ? ['contains_address' => false] : ['matches' => true]);
        }

        return $steps;
    }

    /** @param array<string,mixed> $render */
    private static function catalog(array $render): PrivateDnsAnswerCatalog
    {
        $catalog = ValidatedData::object(json_decode(ValidatedData::string($render['catalog']), true, flags: JSON_THROW_ON_ERROR));

        return new PrivateDnsAnswerCatalog(
            ValidatedData::stringMap($catalog['records']),
            ValidatedData::stringMap($catalog['suffixes']),
            array_map(ValidatedData::stringMap(...), ValidatedData::object($catalog['overrides'])),
        );
    }

    /** @return list<string> */
    private static function caddyBlocks(string $content, int $node): array
    {
        $blocks = array_column(CaddyfileGroups::pieces($content, $node), 'text');
        sort($blocks);

        return $blocks;
    }

    /** @param  array<string,mixed>  $facts
     * @param  list<string>  $known
     */
    private static function revision(int $node, string $path, array $facts, array $known, bool $mayBeAbsent): ?string
    {
        if ($mayBeAbsent && ($facts['state'] ?? null) === 'absent') {
            return null;
        }
        if (($facts['type'] ?? null) !== 'file' || ($facts['uid'] ?? null) !== 0
            || ! in_array($facts['sha256'] ?? null, $known, true)) {
            throw self::revisionConflict($node, $path);
        }

        return ValidatedData::string($facts['sha256']);
    }

    private static function revisionConflict(int $node, string $path): ResourceOperationException
    {
        return new ResourceOperationException('owned_revision_conflict', "The publication file {$path} on Node {$node} does not match an owned revision.", 409);
    }

    /**
     * @param  array<string,array{0:string,1:array<string,mixed>}>  $requests
     * @return array<string,array<string,mixed>>
     */
    private function read(int $node, array $requests): array
    {
        return $this->receipts->read($node, $requests) ?? throw InstanceUnregisterCleanup::unavailable();
    }

    /** @return array<string,mixed> */
    private static function file(string $path, string $content, ?string $sha, string $group = 'root', string $mode = '0644'): array
    {
        return ['path' => $path, 'content' => ['blob' => ['content' => $content]], 'from_sha256' => $sha,
            'owner' => ['user' => 'root', 'group' => $group, 'mode' => $mode]];
    }

    /** @param  list<array<string,mixed>>  $files */
    private static function recovery(string $removal, int $node, string $resource, array $files): string
    {
        $revision = hash('sha256', json_encode($files, JSON_THROW_ON_ERROR));

        return RouteWithdrawalSteps::Recovery."/unregister-{$removal}-{$node}-{$resource}-{$revision}";
    }

    /**
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>|null  $expect
     * @return array<string,mixed>
     */
    private static function step(int $node, string $action, array $input, ?array $expect = null): array
    {
        return ['node' => $node, 'action' => $action, 'input' => $input, 'budget_ms' => 60_000,
            ...($expect === null ? [] : ['expect' => $expect])];
    }
}
