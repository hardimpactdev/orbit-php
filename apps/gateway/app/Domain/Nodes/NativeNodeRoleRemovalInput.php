<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Metrics\MetricsContainerPlan;
use App\Domain\Metrics\MetricsExporterProjection;
use App\Domain\Metrics\MetricsGatewayResolver;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Routes\NativeCaddyPublicationInput;
use App\Domain\Routes\NativeClusterRouterIntent;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\CaddySiteRoles;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Infrastructure\Firewall\UfwManagedRule;
use App\Infrastructure\Fleet\Footprint\TmpfilesFootprintArtifact;
use App\Infrastructure\Nodes\NodeRoleFirewallInput;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Route;
use App\Support\ValidatedData;

/** Reusable public contract for node-role-remove; role policy stays in the canonical capture. */
final readonly class NativeNodeRoleRemovalInput
{
    /** A source names a relocation: its target publishes the role and the source withdraws it.
     * @return list<array<string,mixed>>
     */
    public function publications(Node $node, RoleName $role, bool $machineDeleted = false, ?Node $source = null): array
    {
        $duties = app(NodeRolePublicationInput::class)->capture($node, $role, $source);
        if ($role === RoleName::Metrics) {
            // The canonical fleet capture owns its membership. Disable both service
            // publication kinds as well as the Gateway site when Metrics leaves.
            foreach (app(MetricsExporterProjection::class)->for($node) as $member) {
                if (! $member->selection->selected) {
                    continue;
                }
                $target = $member->node;
                if (CaddySiteRoles::nodeExpectsCaddy($target->id)) {
                    $duties['caddy_node_ids'][] = $target->id;
                }
                if ($target->roles()->where('role', RoleName::AppProd)->exists()) {
                    $duties['php_node_ids'][] = $target->id;
                }
            }
        }
        $sites = app(DevelopmentSiteRepository::class)->all();
        $result = [];
        foreach (NodeRolePublicationInput::participants($duties) as $id) {
            if ($machineDeleted && $id === $node->id) {
                continue;
            }
            $member = Node::query()->findOrFail($id);
            $snapshot = app(NativeRoutePublicationInput::class)->snapshot($member, $sites);
            // Removal publishes a complete Caddyfile, not a sparse Route section delta.
            $caddy = $snapshot['caddy'];
            if (is_array($caddy)) {
                unset($caddy['blocks']);
            }
            $result[] = ['node_id' => $id, ...app(NativeCaddyPublicationInput::class)->connectionForNode($member),
                'caddy' => in_array($id, $duties['caddy_node_ids'], true) ? $caddy : null,
                'php' => in_array($id, $duties['php_node_ids'], true) ? $snapshot['php'] : null,
                'dns' => in_array($id, $duties['dns_node_ids'], true) ? $snapshot['dns'] : null];
        }

        return $result;
    }

    /** The caller claims its existing role before capture. No Operation or host effect is admitted here.
     * @param  list<array<string,mixed>>  $before
     * @return array<string,mixed>
     */
    public function capture(Node $node, NodeRole $assignment, array $before, bool $machineDeleted = false, ?NodeRole $desiredAssignment = null, bool $purgeData = false): array
    {
        if ($assignment->node_id !== $node->id || $assignment->status !== LifecycleStatus::Removing
            || ! app(RoleRegistry::class)->removable($assignment->role)) {
            throw new ResourceOperationException('operation.execution_forbidden', 'Removal requires its claimed mutable role assignment.', 422);
        }
        if ($desiredAssignment !== null && (! $desiredAssignment->exists || $desiredAssignment->id !== $assignment->id
            || $desiredAssignment->node_id === $node->id || $desiredAssignment->role !== $assignment->role
            || ! NodeRole::query()->whereKey($desiredAssignment->id)->where('node_id', $desiredAssignment->node_id)
                ->where('role', $assignment->role)->whereIn('status', [LifecycleStatus::Active, LifecycleStatus::Provisioning])->exists())) {
            throw new ResourceOperationException('operation.execution_forbidden', 'Source cleanup requires the actual transferred role assignment.', 422);
        }
        $plan = ['firewall' => app(NodeRoleFirewallInput::class)->remove($node, $assignment->role),
            'runtime' => app(NodeRoleRuntimeInput::class)->removal($node, $assignment->role),
            'certificates' => app(NodeRoleCertificateInput::class)->capture($node, $assignment->role, removing: true)];
        $ssh = $machineDeleted ? null : app(SwampSshExecutionInput::class)->forNode($node);
        $firewall = [];
        $wanted = array_column(RouteExecutionProof::objects(ValidatedData::object($plan['firewall'])['remove']), 'comment');
        foreach (app(NodeFirewallRuleCatalog::class)->ownedByRole($node, $assignment->role) as $rule) {
            if (in_array($rule->shape->comment, $wanted, true)) {
                $firewall[] = ['ssh' => $ssh, 'input' => ['argv' => $rule->removalArguments()], 'rule' => self::rule($rule)];
            }
        }
        // The seed listener's two rules are inserted in front of the member trust, not owned by the role's list.
        if ($assignment->role === RoleName::CiRunner) {
            foreach (app(NodeRoleFirewallInput::class)->proofSeedRules($node) as $rule) {
                $firewall[] = ['ssh' => $ssh, 'input' => ['argv' => $rule->removalArguments()], 'rule' => self::rule($rule)];
            }
        }
        $unitsForFleet = [];
        $containers = [];
        $units = [];
        $files = [];
        $directories = [];
        if ($assignment->role === RoleName::AppDev) {
            $files[] = ['ssh' => $ssh, 'path' => TmpfilesFootprintArtifact::Path];
        }
        $runtime = $plan['runtime'];
        if (is_array($runtime)) {
            if ($assignment->role === RoleName::Analytics) {
                $containers[] = ValidatedData::string($runtime['name']);
            } elseif ($assignment->role === RoleName::Metrics) {
                $containers = ['orbit-metrics-prometheus', 'orbit-metrics-grafana', 'orbit-metrics-prometheus-orbit-rollback', 'orbit-metrics-grafana-orbit-rollback'];
            } elseif ($assignment->role === RoleName::WebSocket) {
                $units[] = 'orbit-websocket.service';
            }
        }
        if ($assignment->role === RoleName::Gateway) {
            $units[] = 'orbit-gateway-dns.service';
            if (app(GatewayPrivateDnsState::class)->owned($node->id)
                && ! $node->roles()->where('role', RoleName::Vpn)->exists()) {
                $units = [...$units, 'orbit-private-dns.socket', 'orbit-private-dns.service'];
                $files = [...$files, ['ssh' => $ssh, 'path' => '/var/lib/orbit/private-dns/catalog.json'],
                    ['ssh' => $ssh, 'path' => '/var/lib/orbit/private-dns/catalog.json.loaded']];
                $directories[] = ['ssh' => $ssh, 'path' => '/var/lib/orbit/private-dns/releases'];
            }
        }
        if ($assignment->role === RoleName::CiRunner) {
            $units[] = CiRunnerStateFiles::Timer;
            foreach (['/etc/systemd/system/'.CiRunnerStateFiles::Service, CiRunnerStateFiles::Script, CiRunnerStateFiles::Hold, CiRunnerStateFiles::Output] as $path) {
                $files[] = ['ssh' => $ssh, 'path' => $path];
            }
            $directories[] = ['ssh' => $ssh, 'path' => CiRunnerStateFiles::HoldState];
        }
        $reloads = $units === [] ? [] : [['ssh' => $ssh, 'input' => []]];
        if ($assignment->role === RoleName::Metrics) {
            $catalog = app(NodeFirewallRuleCatalog::class);
            $gateway = app(MetricsGatewayResolver::class)->resolve();
            foreach ([$catalog->metricsGrafanaUpstream($node, ValidatedData::string($gateway->wireguard_ip)), $catalog->metricsGrafanaIsolation($node)] as $rule) {
                $firewall[] = ['ssh' => $ssh, 'input' => ['argv' => $rule->removalArguments()], 'rule' => self::rule($rule)];
            }
            foreach (app(MetricsExporterProjection::class)->for($node) as $member) {
                if (! $member->selection->selected) {
                    continue;
                }
                $target = $member->node;
                $connection = app(SwampSshExecutionInput::class)->forNode($target);
                if ($desiredAssignment === null) {
                    $paths = NodeRemovalResources::footprints($connection);
                    foreach ($paths['units'] as $unit) {
                        $unitsForFleet[] = ['ssh' => $connection, 'input' => ['unit' => $unit]];
                    }
                    $files = [...$files, ...$paths['files']];
                    $directories = [...$directories, ...$paths['directories']];
                    $reloads[] = ['ssh' => $connection, 'input' => []];
                }
                $catalog = app(NodeFirewallRuleCatalog::class);
                $rules = [$catalog->metricsExporter($target, $node), $catalog->metricsCadvisor($target, $node)];
                foreach (['caddy', 'fpm'] as $kind) {
                    foreach ($desiredAssignment === null ? [true, false] : [true] as $allow) {
                        $rules[] = $catalog->metricsService($target, $node, $kind, $allow);
                    }
                }
                foreach ($rules as $rule) {
                    $firewall[] = ['ssh' => $connection, 'input' => ['argv' => $rule->removalArguments()], 'rule' => self::rule($rule)];
                }
            }
        }
        $commands = [];
        // The typed twins of the commands and listener lines: what the Rust receipt plan runs. The Swamp workflow of a
        // node.remove child reads the command lines.
        $native = [];
        if ($assignment->role === RoleName::Router) {
            // Only a stale row is removable (StaleRouterAssignment): it serves no Router site and no DNS answer, so the
            // withdrawal is its LAN rules and the Router certificates of this Node. Caddy stays; the publication rebuilds it.
            foreach (app(NodeFirewallRuleCatalog::class)->forRole($node, RoleName::Router) as $rule) {
                $firewall[] = ['ssh' => $ssh, 'input' => ['argv' => $rule->removalArguments()], 'rule' => self::rule($rule)];
            }
            $routes = Route::query()->where('cluster_id', $assignment->cluster_id)->orderBy('id')->get();
            $paths = array_map(static fn (string $scope): string => '/etc/caddy/orbit-certificates/'.$scope, NativeClusterRouterIntent::certificateScopes($routes));
            if ($paths !== []) {
                $commands[] = ['ssh' => $ssh, 'command' => 'timeout 60 rm -rf -- '.implode(' ', $paths),
                    'only_if' => 'test -d /etc/caddy/orbit-certificates'];
                foreach ($paths as $path) {
                    $native[] = ['ssh' => $ssh, 'kind' => 'directory', 'path' => $path];
                }
            }
        }
        if ($assignment->role === RoleName::Gateway) {
            $files[] = ['ssh' => $ssh, 'path' => '/etc/systemd/system/wg-quick@orbit.service.d/orbit-gateway-dns.conf'];
            $reloads[] = ['ssh' => $ssh];
            $commands[] = ['ssh' => $ssh, 'command' => 'timeout 60 resolvectl revert orbit',
                'only_if' => 'test ! -e /etc/wireguard/orbit.dns-link && ip link show dev orbit >/dev/null 2>&1'];
            $native[] = ['ssh' => $ssh, 'kind' => 'resolved_revert', 'link' => 'orbit', 'unless_path' => '/etc/wireguard/orbit.dns-link'];
        }
        if ($assignment->role === RoleName::Metrics) {
            foreach (['/etc/orbit/metrics/prometheus.yml', '/etc/orbit/metrics/grafana/grafana.ini',
                '/etc/orbit/metrics/grafana/provisioning/datasources/prometheus.yml',
                '/etc/orbit/metrics/grafana/provisioning/dashboards/provider.yml',
                '/etc/orbit/metrics/grafana/dashboards/orbit-node-resources.json',
                '/etc/orbit/metrics/grafana/dashboards/orbit-caddy.json', '/etc/orbit/metrics/grafana/dashboards/orbit-fpm.json',
                '/etc/orbit/metrics/grafana/admin-password', '/etc/orbit/metrics/.orbit-owner'] as $path) {
                $files[] = ['ssh' => $ssh, 'path' => $path];
            }
            if ($purgeData) {
                foreach (['orbit-metrics-prometheus-data', 'orbit-metrics-grafana-data'] as $volume) {
                    $commands[] = ['ssh' => $ssh, 'command' => 'timeout 60 docker volume rm -- '.$volume,
                        'only_if' => 'docker volume inspect '.$volume.' >/dev/null 2>&1'];
                    $native[] = ['ssh' => $ssh, 'kind' => 'volume', 'name' => $volume,
                        'labels' => app(MetricsContainerPlan::class)->retainedVolumes()[$volume] ?? ['com.orbit.managed' => 'metrics']];
                }
            }
        }
        if ($assignment->role === RoleName::WebSocket && $purgeData && is_array($runtime)) {
            $path = ValidatedData::string($runtime['install_path']);
            $files[] = ['ssh' => $ssh, 'path' => $path];
            $directories[] = ['ssh' => $ssh, 'path' => $path.'.releases'];
        }
        $listener = [];
        if ($assignment->role === RoleName::CiRunner) {
            // The seed listener (docs/reference/node-provisioning.md#the-seed-listener): the Node finds its trust entry by name, so the
            // Gateway never needs the fingerprint, and unsets only its own listener address. It goes before the firewall rules.
            $trust = 'incus config trust list --format csv,noheader -c nF';
            $listener[] = ['ssh' => $ssh, 'command' => 'timeout 60 sh -c '.escapeshellarg($trust." | awk -F, '\$1 == \"".ProofSeeds::TrustName."\" { print \$2 }' | xargs -r -n 1 incus config trust remove"),
                'only_if' => $trust.' | cut -d, -f1 | grep -qx '.ProofSeeds::TrustName];
            $listener[] = ['ssh' => $ssh, 'command' => 'timeout 60 incus config unset core.https_address',
                'only_if' => 'test "$(incus config get core.https_address)" = '.escapeshellarg($node->wireguard_ip.':'.ProofSeeds::ListenerPort)];
            $native[] = ['ssh' => $ssh, 'kind' => 'listener', 'address' => $node->wireguard_ip.':'.ProofSeeds::ListenerPort, 'trust_name' => ProofSeeds::TrustName];
        }
        if ($assignment->role === RoleName::CiRunner && $purgeData) {
            foreach (['project' => 'orbit-ci', 'network' => 'orbitci0', 'network acl' => 'orbit-ci-egress'] as $type => $name) {
                $commands[] = ['ssh' => $ssh, 'command' => 'timeout 60 incus '.$type.' delete '.$name,
                    'only_if' => 'incus '.$type.' show '.$name.' >/dev/null 2>&1'];
                $native[] = ['ssh' => $ssh, 'kind' => 'incus', 'type' => $type, 'name' => $name];
            }
        }
        $certificates = [];
        foreach (RouteExecutionProof::objects(ValidatedData::object($plan['certificates'])['withdrawals']) as $entry) {
            if ($machineDeleted && $entry['node_id'] === $node->id) {
                continue;
            }
            $certificates[] = ['ssh' => app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail(ValidatedData::integer($entry['node_id']))), 'path' => '/etc/caddy/orbit-'.str_replace('role-', '', ValidatedData::string($entry['scope'])).'-cert-current'];
        }
        $publications = [];
        foreach ($this->publications($node, $assignment->role, $machineDeleted) as $after) {
            $prior = array_find($before, static fn (array $member): bool => $member['node_id'] === $after['node_id']);
            if ($prior === null) {
                throw new \LogicException('Role removal needs its complete prior publication.');
            }
            $publications[] = ['node_id' => $after['node_id'], 'control_node_id' => SwampNode::id(),
                'host_keys' => $after['host_keys'], 'connection' => $after['connection'],
                'before' => array_intersect_key($prior, array_flip(['caddy', 'php', 'dns'])),
                'after' => array_intersect_key($after, array_flip(['caddy', 'php', 'dns']))];
        }

        $input = ['schema_version' => 1, 'node_id' => $node->id, 'assignment_id' => $assignment->id,
            'role' => $assignment->role->value, 'ssh' => $ssh, 'publications' => $publications,
            'public_ssh' => $node->hostRoles()->whereKeyNot($assignment->id)->exists() ? [] : [['ssh' => $ssh,
                'input' => ['argv' => ['ufw', ...array_slice(app(NodeFirewallRuleCatalog::class)->publicSshRecovery($node)->arguments, 2)]],
                'rule' => self::rule(app(NodeFirewallRuleCatalog::class)->publicSshRecovery($node))]],
            'stop_units' => [...$unitsForFleet, ...array_map(static fn (string $unit): array => ['ssh' => $ssh, 'input' => ['unit' => $unit]], $units)],
            'files' => [...$files, ...array_map(static fn (string $unit): array => ['ssh' => $ssh, 'path' => '/etc/systemd/system/'.$unit], $units)],
            'commands' => $commands, 'directories' => $directories, 'reload_units' => $reloads,
            'remove_units' => array_map(static fn (string $unit): array => ['ssh' => $ssh, 'input' => ['unit' => $unit]], $units),
            'stop_containers' => array_map(static fn (string $name): array => ['ssh' => $ssh, 'input' => ['name' => $name, 'action' => 'stop']], $containers),
            'remove_containers' => array_map(static fn (string $name): array => ['ssh' => $ssh, 'input' => ['name' => $name, 'action' => 'rm']], $containers),
            'firewall' => $firewall, 'certificates' => $certificates, 'seed_listener' => $listener, 'native' => $native,
            'ci_host' => $assignment->role === RoleName::CiRunner ? [['ssh' => $ssh, 'input' => []]] : []];
        foreach (['public_ssh', 'stop_units', 'files', 'directories', 'commands', 'reload_units', 'remove_units', 'stop_containers', 'remove_containers', 'firewall', 'ci_host', 'seed_listener', 'native'] as $field) {
            $input[$field] = array_values(array_filter($input[$field], static fn (array $action): bool => $action['ssh'] !== null));
        }

        return $input;
    }

    /** A catalogue rule in `ufw.ensure_rule`'s exact form, without its `ensure`.
     * @return array<string,mixed>
     */
    public static function rule(UfwManagedRule $rule): array
    {
        $shape = $rule->shape;
        $route = ($rule->arguments[2] ?? null) === 'route';

        return ['action' => $shape->action, 'route' => $route, 'source' => $shape->source, 'destination' => $shape->destination,
            'port' => $shape->port, 'protocol' => $shape->protocol, 'comment' => $shape->comment,
            ...($shape->inInterface === null ? [] : ['interface_in' => $shape->inInterface]),
            ...($shape->outInterface === null ? [] : ['interface_out' => $shape->outInterface])];
    }
}
