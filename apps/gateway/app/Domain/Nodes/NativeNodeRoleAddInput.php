<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Data\Nodes\NodeSettingsData;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Fleet\NodeFootprint as DesiredNodeFootprint;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Metrics\MetricsFleetCapture;
use App\Domain\Nodes\Storage\ConfiguredStoragePathValidator;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteRenderContext;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ToolManagerIntent;
use App\Domain\Tools\ToolManagerName;
use App\Infrastructure\Fleet\Footprint\PhpRuntimeFootprintArtifact;
use App\Infrastructure\MachineSoftware\PhpBuildInstaller;
use App\Infrastructure\MachineSoftware\RecipeLoader;
use App\Infrastructure\Nodes\NodeBootstrapPackageCatalog;
use App\Infrastructure\Nodes\NodePrivateDnsListenerFootprint;
use App\Infrastructure\Nodes\NodeRoleFirewallInput;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Support\ValidatedData;

/** Role-owned resources only. Node convergence owns the observer and CLI. */
final readonly class NativeNodeRoleAddInput
{
    /** The Orbit root in the system trust store, where route sites install it beside an Orbit CA leaf. */
    public const string OrbitRootPath = '/usr/local/share/ca-certificates/orbit-managed-root-ca.crt';

    /** @param array<string,mixed> $snapshot
     * @param  list<array<string,mixed>>  $before
     * @return array{intent:array<string,mixed>,execution_secrets:array<string,mixed>,participant_node_ids:list<int>}
     */
    public function capture(Node $node, NodeRole $assignment, array $snapshot, array $before, Operation $operation, bool $converge = false, bool $includePublications = true): array
    {
        if ($assignment->node_id !== $node->id || ! $assignment->exists) {
            throw new ResourceOperationException('operation.execution_forbidden', 'Role resources require their admitted assignment.', 422);
        }
        $role = $assignment->role;
        $resources = $this->nodeResources($node, $role);
        ['packages' => $packages, 'caddy' => $caddy, 'php' => $php] = $resources;
        $certificates = ValidatedData::object($snapshot['certificates']);
        $leafIdentity = static fn (array $leaf): array => ['node_id' => ValidatedData::integer($leaf['node_id']), 'scope' => ValidatedData::string($leaf['scope'])];
        $prospective = ['leaves' => array_map($leafIdentity, RouteExecutionProof::objects($certificates['leaves'])),
            'withdrawals' => array_map($leafIdentity, RouteExecutionProof::objects($certificates['withdrawals']))];
        $publications = [];
        if ($includePublications) {
            $publications = app(RouteRenderContext::class)->renderRoleCertificates($prospective,
                fn (): array => app(NativeNodeRoleRemovalInput::class)->publications($node, $role));
            $previous = array_column($before, null, 'node_id');
            $publications = array_map(static fn (array $publication): array => [
                'node_id' => $publication['node_id'], 'connection' => $publication['connection'], 'host_keys' => $publication['host_keys'],
                'before' => ['php' => $previous[ValidatedData::integer($publication['node_id'])]['php'] ?? null, 'dns' => $previous[ValidatedData::integer($publication['node_id'])]['dns'] ?? null],
                'after' => ['caddy' => $publication['caddy'], 'php' => $publication['php'], 'dns' => $publication['dns']],
            ], $publications);
        }

        $runtime = app(NativeNodeRoleRuntimeInput::class)->capture($node, $assignment, $snapshot, $operation, $converge);
        $wantedArtifacts = array_values(array_filter([
            $caddy ? 'caddy-package' : null,
            $php !== [] ? 'php-runtime' : null,
            $role === RoleName::AppDev ? 'tmpfiles' : null,
        ]));
        $artifactDigests = [];
        if ($wantedArtifacts !== []) {
            $desired = clone $node;
            $desired->setRelation('roles', $node->roles->map(static fn (NodeRole $member): NodeRole => $member->id === $assignment->id
                ? (clone $member)->forceFill(['status' => LifecycleStatus::Active]) : $member));
            $artifactDigests = app(DesiredNodeFootprint::class)->expected($desired, $wantedArtifacts)->artifacts;
        }
        $publicationByNode = array_column($publications, null, 'node_id');
        $exporters = [];
        $prometheus = null;
        if ($includePublications && $snapshot['metrics_fleet'] !== null) {
            $fleet = ValidatedData::object($snapshot['metrics_fleet']);
            $metrics = Node::query()->findOrFail(ValidatedData::integer($fleet['metrics_node_id']));
            $metricsSsh = app(SwampSshExecutionInput::class)->forNode($metrics);
            $configuration = ValidatedData::stringMap($fleet['runtime_files'])['/etc/orbit/metrics/prometheus.yml'];
            foreach (MetricsFleetCapture::members($fleet) as $member) {
                $target = Node::query()->findOrFail(ValidatedData::integer($member['node_id']));
                $enabled = $member['selected'] === true;
                $service = app(RouteRenderContext::class)->renderRoleCertificates($prospective,
                    fn (): array => app(MetricsFleetCapture::class)->forExporter($metrics, $target, $enabled));
                $publication = $publicationByNode[$target->id]['after'] ?? [];
                if (($publication['caddy'] ?? null) !== null) {
                    $service['caddy'] = null;
                }
                $exporters[] = ['exporter_node_id' => $target->id, 'enabled' => $enabled, 'metrics_address' => $metrics->wireguard_ip,
                    'apt_proxy' => null,
                    'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($target),
                    'runtime' => ['ssh_execution' => $metricsSsh, 'configuration' => $configuration], 'compose_only' => true,
                    'service' => $service];
            }
            $prometheus = ['node_id' => $metrics->id, 'ssh' => $metricsSsh, 'configuration' => $configuration,
                'candidate' => '/etc/orbit/metrics/prometheus-role-'.$operation->id.'.yml', 'checks' => []];
            foreach ($exporters as $exporter) {
                foreach (ValidatedData::stringList(ValidatedData::object($exporter['service'])['checks']) as $index => $url) {
                    $prometheus['checks'][] = ['node_id' => $exporter['exporter_node_id'], 'ssh' => $metricsSsh, 'url' => $url, 'index' => $index];
                }
            }
        }
        $intent = ['node_id' => $node->id, 'assignment_id' => $assignment->id, 'role' => $role->value,
            'ssh' => app(SwampSshExecutionInput::class)->forNode($node),
            'releases' => ValidatedData::object($snapshot['prerequisites'])['releases'],
            'packages' => array_values(array_diff($packages, ['caddy'])),
            'apt_proxy' => null,
            'caddy_package' => $caddy ? NativeCaddyPackageInput::make() : null,
            'directories' => $resources['directories'], 'files' => $resources['files'], 'php_packages' => $resources['php_packages'], 'php' => $php,
            'managers' => $resources['managers'], 'bun' => $resources['bun'], 'certificates' => $snapshot['certificates'], 'publications' => $publications, 'runtime' => $runtime['intent'],
            'exporters' => $exporters, 'prometheus' => $prometheus, 'artifact_digests' => $artifactDigests,
            'services' => $resources['services'],
            'firewall' => app(NodeRoleFirewallInput::class)->convergeCommands($node, $role)];

        $gatewayDns = $runtime['intent']['gateway_dns'];
        if (is_array($gatewayDns) && (isset($gatewayDns['listener']) || isset($gatewayDns['withdraw']))) {
            $intent['playbook'] = 'operation-node-role-add-local-dns.yml';
        }

        // Every admission builds this plan in its transaction, before dispatch can start machine work.
        app(GatewayPrivateDnsState::class)->claim($node->id, $runtime['intent']);

        return ['intent' => $intent, 'execution_secrets' => $runtime['execution_secrets'], 'participant_node_ids' => [SwampNode::id(), $node->id]];
    }

    /**
     * Render the resources shared by standalone role admission and Node convergence.
     *
     * @return array{packages:list<string>,caddy:bool,directories:list<array<string,string>>,files:list<array<string,string>>,php:list<array<string,mixed>>,php_packages:list<array<string,mixed>>,managers:list<array<string,mixed>>,bun:?array<string,mixed>,services:list<array{name:string,index:int}>}
     */
    public function nodeResources(Node $node, RoleName $role): array
    {
        $packages = app(NodeBootstrapPackageCatalog::class)->forRole($node, $role);
        $caddy = in_array('caddy', $packages, true);
        $services = [...($caddy ? ['caddy.service'] : []),
            ...(in_array('docker.io', $packages, true) ? ['docker.service'] : [])];
        if ($role === RoleName::CiRunner) {
            $services[] = 'incus.socket';
        }

        $home = $node->user === 'root' ? '/root' : '/home/'.$node->user;
        $php = in_array($role, [RoleName::AppDev, RoleName::AppProd], true)
            ? app(PhpRuntimeFootprintArtifact::class)->inputs($node) : [];
        $directories = [];
        $files = [];
        $managers = [];
        $bun = null;
        $phpPackages = [];
        if (in_array($role, [RoleName::AppDev, RoleName::AppProd], true)) {
            foreach ([ToolManagerName::Vp, ToolManagerName::Composer] as $manager) {
                $managers[] = ['manager' => $manager->value, 'platform' => $node->platform,
                    'architecture' => MachineArchitecture::normalize($node->architecture), 'user' => $node->user,
                    'setup' => app(ToolManagerIntent::class)->nativeInput($node, $manager)];
            }
            $recipe = new RecipeLoader()->load();
            $build = PhpBuildInstaller::input($recipe, array_map(static fn (array $configuration): string => ValidatedData::string($configuration['version']), $php), $role === RoleName::AppDev,
                extras: 'keep', fpm: 'all', opentelemetry: true);
            $phpPackages = $this->phpPackages($build);
            $directories[] = ['path' => '/var/cache/orbit/role-php', 'owner' => 'root', 'group' => 'root', 'mode' => '0755'];
            $bunPin = $recipe->tools['bun']->forArchitecture('amd64');
            $bunArtifact = $bunPin->artifacts['amd64'];
            $bunRoot = '/opt/orbit/bun/releases/'.$bunArtifact->digest;
            $bun = ['url' => $bunArtifact->location, 'checksum' => $bunArtifact->algorithm.':'.$bunArtifact->digest,
                'path' => '/var/cache/orbit/role-bun/'.$bunArtifact->digest.'.zip', 'dest' => $bunRoot,
                'binary' => $bunRoot.'/bun-linux-x64/bun', 'version' => $bunPin->version, 'user' => $node->user];
            foreach (['/var/cache/orbit/role-bun', '/opt/orbit/bun', '/opt/orbit/bun/bin', '/opt/orbit/bun/releases', $bunRoot] as $path) {
                $directories[] = ['path' => $path, 'owner' => 'root', 'group' => 'root', 'mode' => '0755'];
            }
        }
        if ($role === RoleName::Vpn) {
            $build = PhpBuildInstaller::input(new RecipeLoader()->load(), [NodePrivateDnsListenerFootprint::PhpVersion], false,
                extras: 'keep', fpm: 'none', opentelemetry: false);
            $phpPackages = $this->phpPackages($build);
            if (GatewayReleaseHost::retiredFpm($node)) {
                $phpPackages = array_values(array_filter($phpPackages, static fn (array $package): bool => $package['name'] !== 'php8.5-fpm'));
            }
            $directories[] = ['path' => '/var/cache/orbit/role-php', 'owner' => 'root', 'group' => 'root', 'mode' => '0755'];
        }
        if ($role === RoleName::AppDev) {
            $storage = app(ConfiguredStoragePathValidator::class)->validateEffective(
                NodeSettingsData::from($node->settings ?? []), $node, new ManagedUserAccount($node->user, $node->user, $home));
            $directories[] = ['path' => $storage->value, 'owner' => $node->user, 'group' => $node->user, 'mode' => '0755'];
            array_push($directories, ...AppDevRuntimeFootprint::directories());
            array_push($files, ...AppDevRuntimeFootprint::files());
        }
        foreach ($php as $configuration) {
            $services[] = 'php'.ValidatedData::string($configuration['version']).'-fpm.service';
        }
        if ($caddy) {
            $directories[] = ['path' => '/etc/systemd/system/caddy.service.d', 'owner' => 'root', 'group' => 'root', 'mode' => '0755'];
            $files[] = ['path' => '/etc/systemd/system/caddy.service.d/orbit-vpn.conf',
                'content' => "# Managed by Orbit.\n[Unit]\nAfter=wg-quick@orbit.service\nWants=wg-quick@orbit.service\n",
                'owner' => 'root', 'group' => 'root', 'mode' => '0644'];
        }

        if ($role === RoleName::Ingress) {
            // Ingress sites reach the Router over HTTPS with the system roots, which must hold this root. An Ingress-only Node holds no
            // Orbit CA leaf, so no route site brings the root; the node phase refreshes the system roots when the file changes.
            $files[] = ['path' => self::OrbitRootPath, 'content' => app(LeafCertificateSigner::class)->rootCertificate(),
                'owner' => 'root', 'group' => 'root', 'mode' => '0644'];
        }

        return ['packages' => $packages, 'caddy' => $caddy, 'directories' => $directories, 'files' => $files, 'php' => $php,
            'php_packages' => $phpPackages, 'managers' => $managers, 'bun' => $bun,
            'services' => array_map(static fn (string $name, int $index): array => ['name' => $name, 'index' => $index], $services, array_keys($services))];
    }

    /** @param array<string,mixed> $build
     * @return list<array<string,mixed>>
     */
    private function phpPackages(array $build): array
    {
        return PhpBuildInstaller::packageFiles($build);
    }
}
