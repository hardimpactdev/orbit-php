<?php

declare(strict_types=1);

namespace App\Infrastructure\Firewall;

use App\Domain\Analytics\AnalyticsRoleSettings;
use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\AnalyticsStorageConnection;
use App\Domain\Clusters\ClusterState;
use App\Domain\Firewall\FirewallOperationException;
use App\Domain\Firewall\RouterLanIngressPolicy;
use App\Domain\Instances\InstanceEgress;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceOwnSite;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RoleRegistry;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Routes\PublicRouteEligibility;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WireGuard\Ipv4Subnet;
use App\Domain\WireGuard\LanAddress;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Metrics\MetricsFootprint;
use App\Infrastructure\Metrics\ServiceMetricsConfigRenderer;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Process;

final readonly class NodeFirewallRuleCatalog
{
    /**
     * The DHCP, DNS over TCP and DNS over UDP input rules that a task VM host's VM bridge once had, in that order. No rule is desired
     * under them any more; Node removal still deletes them by comment.
     */
    public const array TaskHostInputComments = ['orbit:task-vms-dhcp', 'orbit:task-vms-dns-tcp', 'orbit:task-vms-dns-udp'];

    /** The same rules that the bridge of a host's task containers once had. */
    public const array TaskContainerInputComments = ['orbit:task-containers-dhcp', 'orbit:task-containers-dns-tcp', 'orbit:task-containers-dns-udp'];

    /**
     * DHCP, the egress proxy and a container's own site for the Instance bridge of every app-dev Node, and no DNS: the proxy
     * resolves every name (docs/reference/development-containers.md#egress-and-dns, #the-own-site-from-inside). A CI Node that hosts
     * proof copies gets DHCP and the proxy only: it runs no Caddy, so a container there has no own site.
     */
    public const array InstanceInputComments = ['orbit:instances-dhcp', InstanceEgress::Comment, ...InstanceOwnSite::Ports];

    /** The lease input of a production release host's bridge (production-release-host.yml): UDP 67 from any port. */
    public const string ProductionDhcpComment = 'orbit:production-dhcp';

    /** @return list<UfwManagedRule> */
    public function instanceHostInput(Node $node): array
    {
        $role = $node->instance_bridge === null ? null : app(InstanceHostIntent::class)->role($node);
        if ($role === null) {
            return $this->productionHostInput($node);
        }
        [$gateway] = Ipv4Subnet::from((string) $node->instance_bridge)->usableRange();

        return [
            $this->dhcpInput(InstanceHostIntent::Network, self::InstanceInputComments[0]),
            InstanceEgress::rule(InstanceHostIntent::Network, $gateway),
            ...($role === RoleName::AppDev ? InstanceOwnSite::rules($gateway) : []),
        ];
    }

    /**
     * A production release host, an active app-prod Node with an Instance bridge (NativeNodeRoleRuntimeInput's
     * `production_releases`): lease requests and the egress proxy on its bridge.
     *
     * @return list<UfwManagedRule>
     */
    private function productionHostInput(Node $node): array
    {
        $production = $node->instance_bridge !== null && $node->roles()->where('role', RoleName::AppProd->value)
            ->where('status', LifecycleStatus::Active->value)->exists();
        if (! $production) {
            return [];
        }
        [$gateway] = Ipv4Subnet::from((string) $node->instance_bridge)->usableRange();
        $network = InstanceHostIntent::Network;

        return [
            new UfwManagedRule(
                new UfwRuleShape(self::ProductionDhcpComment, 'allow', 'in', 'any', 'any', '67', 'udp', $network, null, 'v4'),
                ['sudo', 'ufw', 'allow', 'in', 'on', $network, 'to', 'any', 'port', '67', 'proto', 'udp', 'comment', self::ProductionDhcpComment],
            ),
            InstanceEgress::rule($network, $gateway),
        ];
    }

    /** DHCP from the bridge, under `$comment`. */
    private function dhcpInput(string $network, string $comment): UfwManagedRule
    {
        return new UfwManagedRule(
            new UfwRuleShape($comment, 'allow', 'in', 'any', 'any', '67', 'udp', $network, null, 'v4', '68'),
            ['sudo', 'ufw', 'allow', 'in', 'on', $network, 'proto', 'udp', 'from', 'any', 'port', '68', 'to', 'any', 'port', '67', 'comment', $comment],
        );
    }

    public function __construct(
        private PublicRouteEligibility $publicRoutes = new PublicRouteEligibility,
    ) {}

    /** @return list<UfwManagedRule> */
    public function forNode(Node $node): array
    {
        return [
            $this->publicSshRecovery($node),
            $this->wireguardMemberTrust($node),
        ];
    }

    /**
     * Public SSH to the Node's SSH port, which bootstrap opens and the first active role closes.
     */
    public function publicSshRecovery(Node $node): UfwManagedRule
    {
        return $this->rule('orbit:public-ssh-recovery', (string) $node->public_ssh_port);
    }

    /**
     * Baseline rules role converge keeps on the Node right now.
     *
     * `forNode()` still returns both constructors so bootstrap and public-SSH restore can apply
     * the recovery rule after roles exist. The first active role closes public SSH.
     *
     * @return list<UfwManagedRule>
     */
    public function desiredBaseline(Node $node): array
    {
        $wireguard = $this->wireguardMemberTrust($node);

        if ($this->activeRoleClosesPublicSsh($node)) {
            return [$wireguard];
        }

        return [
            $this->publicSshRecovery($node),
            $wireguard,
        ];
    }

    private function activeRoleClosesPublicSsh(Node $node): bool
    {
        if ($node->relationLoaded('roles')) {
            $recordOnly = app(RoleRegistry::class)->recordOnly();

            return $node->roles->contains(
                static fn (NodeRole $assignment): bool => $assignment->status === LifecycleStatus::Active && ! in_array($assignment->role->value, $recordOnly, true),
            );
        }

        return $node->hostRoles()->where('status', LifecycleStatus::Active)->exists();
    }

    /** @return list<UfwManagedRule> */
    public function forRole(Node $node, RoleName $role): array
    {
        return match ($role) {
            RoleName::Gateway => [
                $this->rule('orbit:gateway-https', '443', 'any', 'orbit'),
                // The machine bus: Node executors reach nats-server over WireGuard only, once the Gateway runs it (ADR 0271).
                ...(GatewayBus::enabled() ? [$this->rule('orbit:gateway-nats', (string) GatewayBus::port(), 'any', 'orbit')] : []),
                ...(($port = GatewayBus::wsPort()) !== null ? [$this->rule('orbit:gateway-nats-ws', (string) $port, 'any', 'orbit')] : []),
            ],
            RoleName::CiRunner => [new UfwManagedRule(
                new UfwRuleShape('orbit-ci-runners', 'allow', 'fwd', 'any', 'any', 'any', 'any', 'orbitci0', null, null),
                ['sudo', 'ufw', 'route', 'allow', 'in', 'on', 'orbitci0', 'comment', 'orbit-ci-runners'],
            )],
            RoleName::Vpn => [...$this->vpnLanSsh($node), $this->vpnPeerForwarding()],
            RoleName::Router => $this->routerLanIngress($node),
            RoleName::Ingress => $this->ingressPublicHttp($node),
            RoleName::AppDev => [],
            RoleName::AppProd => [],
            RoleName::Metrics, RoleName::Database => [],
            // WireGuard member trust already admits swamp.orbit on 443.
            RoleName::WebSocket, RoleName::Swamp, RoleName::Agent => [],
            RoleName::Analytics => [
                $this->rule('orbit:analytics-https', '443', $this->wireguardIp($node), 'orbit'),
                ...$this->analyticsLocalStorage($node),
            ],
        };
    }

    /**
     * Plausible reaches a storage Process on another Node over WireGuard, which every managed Node
     * already admits. A storage Process on the role's own Node is different: the request leaves
     * the `plausible` container through the Docker bridge, so it needs a rule of its own.
     *
     * @return list<UfwManagedRule>
     */
    private function analyticsLocalStorage(Node $node): array
    {
        $settings = $node->exists ? app(AnalyticsRoleSettingsRepository::class)->find($node) : null;

        if (! $settings instanceof AnalyticsRoleSettings) {
            return [];
        }

        $rules = [];

        foreach ([
            ['orbit:analytics-postgres-local', $settings->postgresProcessId, 5432],
            ['orbit:analytics-clickhouse-local', $settings->clickhouseProcessId, 8123],
        ] as [$comment, $processId, $containerPort]) {
            $process = Process::query()->find($processId);

            if (! $process instanceof Process || $process->owner_type !== Node::class || $process->owner_id !== $node->id) {
                continue;
            }

            try {
                $port = AnalyticsStorageConnection::publishedPort($process, $containerPort);
            } catch (ResourceOperationException) {
                continue;
            }

            $rules[] = $this->rule($comment, (string) $port, $this->wireguardIp($node), 'docker0', replacePort: true);
        }

        return $rules;
    }

    /**
     * Every rule the role can own on the Node, whether or not its condition holds now. Role removal closes
     * all of them, so a rule that outlived its condition does not outlive the role.
     *
     * @return list<UfwManagedRule>
     */
    public function ownedByRole(Node $node, RoleName $role): array
    {
        return match ($role) {
            RoleName::Ingress => $this->ingressRules(),
            default => $this->forRole($node, $role),
        };
    }

    /** @return non-empty-list<UfwManagedRule> */
    public function retiredForRole(Node $node, RoleName $role): array
    {
        $rules = [$this->rule('orbit:vpn-ssh', '22', $this->wireguardIp($node), 'orbit')];

        if ($role === RoleName::Ingress) {
            return $this->ingressPublicHttp($node) === [] ? [...$rules, ...$this->ingressRules()] : $rules;
        }

        if ($role === RoleName::AppProd) {
            return [
                ...$rules,
                $this->rule('orbit:app-prod-http', '80'),
                $this->rule('orbit:app-prod-https', '443'),
            ];
        }

        if ($role !== RoleName::AppDev) {
            return $rules;
        }

        return [
            ...$rules,
            $this->rule('orbit:app-dev-http', '80', $this->wireguardIp($node), 'orbit'),
            $this->rule('orbit:app-dev-https', '443', $this->wireguardIp($node), 'orbit'),
            $this->rule('orbit:app-dev-direct-http', '80'),
            $this->rule('orbit:app-dev-direct-https', '443'),
        ];
    }

    /** @return list<UfwManagedRule> */
    private function ingressPublicHttp(Node $node): array
    {
        $assignment = NodeRole::query()
            ->where('node_id', $node->id)
            ->where('role', RoleName::Ingress)
            ->first();

        if (! $assignment instanceof NodeRole || $assignment->cluster_id === null) {
            return [];
        }

        if (! $this->publicRoutes->clusterHasActivePublicRoute($assignment->cluster_id)) {
            return [];
        }

        return $this->ingressRules();
    }

    /** @return non-empty-list<UfwManagedRule> */
    private function ingressRules(): array
    {
        return [
            $this->rule('orbit:ingress-http', '80'),
            $this->rule('orbit:ingress-https', '443'),
        ];
    }

    /**
     * @param  array<int, array{cluster_id?: ?int, lan_ip?: ?string, status?: LifecycleStatus, wireguard_ip?: ?string, wireguard_public_key?: ?string}>  $nodeOverrides
     * @param  array<int, array{state?: ClusterState}>  $clusterOverrides
     * @return list<UfwManagedRule>
     */
    public function routerLanIngress(
        Node $node,
        array $nodeOverrides = [],
        array $clusterOverrides = [],
    ): array {
        $policy = new RouterLanIngressPolicy;
        $router = $nodeOverrides === []
            ? $node
            : $this->withNodeOverrides($node, $nodeOverrides[$node->id] ?? []);
        $destination = is_string($router->lan_ip) ? $router->lan_ip : null;

        if ($destination === null || filter_var($destination, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            return [];
        }

        $rules = [];

        foreach ($policy->eligibleSources($node, $nodeOverrides, $clusterOverrides) as $source) {
            foreach (array_keys(RouterLanIngressPolicy::Families) as $prefix) {
                $rules[] = $this->routerLanIngressRule((string) $source->lan_ip, $destination, $source->id, $prefix);
            }
        }

        return $rules;
    }

    /**
     * SSH to the hub's LAN address from its private network, so a Node there can read the hub's host key before it moves its
     * tunnel to the LAN (ADR 0251). None while the hub records no IPv4 `lan_ip`.
     *
     * @return list<UfwManagedRule>
     */
    public function vpnLanSsh(Node $hub): array
    {
        $address = $hub->lan_ip;
        if (! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            return [];
        }
        $network = LanAddress::network($address);

        return [new UfwManagedRule(
            new UfwRuleShape('orbit:vpn-lan-ssh', 'allow', 'in', $network, $address, '22', 'tcp', null, null, 'v4'),
            ['sudo', 'ufw', 'allow', 'in', 'proto', 'tcp', 'from', $network, 'to', $address, 'port', '22', 'comment', 'orbit:vpn-lan-ssh'],
        )];
    }

    /**
     * Routed traffic from one WireGuard member to another through the hub, in and out on `orbit`, within the VPN subnet. UFW's routed
     * policy denies it otherwise. The arguments are those of the rule an operator added by hand on the production hub, so the converge
     * finds it in place (docs/cli/firewall/index.mdx#vpn-peer-forwarding).
     */
    public function vpnPeerForwarding(): UfwManagedRule
    {
        $subnet = Ipv4Subnet::from(app(VpnSettings::class)->subnet())->value();
        $comment = 'orbit:vpn-peer-forwarding';

        return new UfwManagedRule(
            new UfwRuleShape($comment, 'allow', 'fwd', $subnet, $subnet, 'any', 'any', 'orbit', 'orbit', 'v4'),
            ['sudo', 'ufw', 'route', 'allow', 'in', 'on', 'orbit', 'out', 'on', 'orbit', 'from', $subnet, 'to', $subnet, 'comment', $comment],
        );
    }

    public function routerLanIngressRule(
        string $source,
        string $destination,
        int $sourceNodeId,
        string $prefix = RouterLanIngressPolicy::CommentPrefix,
    ): UfwManagedRule {
        $comment = new RouterLanIngressPolicy()->commentFor($sourceNodeId, $prefix);
        $family = RouterLanIngressPolicy::Families[$prefix];

        return new UfwManagedRule(
            new UfwRuleShape(
                comment: $comment,
                action: 'allow',
                direction: 'in',
                source: $source,
                destination: $destination,
                port: $family['port'],
                protocol: $family['protocol'],
                inInterface: null,
                outInterface: null,
                family: 'v4',
            ),
            [
                'sudo',
                'ufw',
                'allow',
                'in',
                'proto',
                $family['protocol'],
                'from',
                $source,
                'to',
                $destination,
                'port',
                $family['port'],
                'comment',
                $comment,
            ],
        );
    }

    /**
     * @param  array{cluster_id?: ?int, lan_ip?: ?string, status?: LifecycleStatus, wireguard_ip?: ?string, wireguard_public_key?: ?string}  $override
     */
    private function withNodeOverrides(Node $node, array $override): Node
    {
        if ($override === []) {
            return $node;
        }

        $clone = clone $node;

        foreach (['cluster_id', 'lan_ip', 'status', 'wireguard_ip', 'wireguard_public_key'] as $attribute) {
            if (array_key_exists($attribute, $override)) {
                $clone->setAttribute($attribute, $override[$attribute]);
            }
        }

        return $clone;
    }

    private function wireguardMemberTrust(Node $node): UfwManagedRule
    {
        $destination = $this->wireguardIp($node);

        return new UfwManagedRule(
            new UfwRuleShape(
                comment: 'orbit:wireguard-members',
                action: 'allow',
                direction: 'in',
                source: 'any',
                destination: $destination,
                port: 'any',
                protocol: 'any',
                inInterface: 'orbit',
                outInterface: null,
                family: 'v4',
            ),
            [
                'sudo',
                'ufw',
                'allow',
                'in',
                'on',
                'orbit',
                'to',
                $destination,
                'comment',
                'orbit:wireguard-members',
            ],
        );
    }

    public function metricsExporter(Node $node, Node $metricsNode): UfwManagedRule
    {
        return $this->metricsRule(
            MetricsFootprint::ExporterFirewallComment,
            $this->metricsExporterAddress($metricsNode),
            $this->metricsExporterAddress($node),
            MetricsFootprint::ExporterPort,
        );
    }

    public function metricsCadvisor(Node $node, Node $metricsNode): UfwManagedRule
    {
        return $this->metricsRule(
            MetricsFootprint::CadvisorFirewallComment,
            $this->metricsExporterAddress($metricsNode),
            $this->metricsExporterAddress($node),
            MetricsFootprint::CadvisorPort,
        );
    }

    /** @return list<UfwManagedRule> The tagged inbound rules shared by exporter enable and disable. */
    public function metricsExporterAllows(Node $node, Node $metricsNode): array
    {
        return [
            $this->metricsExporter($node, $metricsNode),
            $this->metricsCadvisor($node, $metricsNode),
            $this->metricsService($node, $metricsNode, 'fpm', true),
            $this->metricsService($node, $metricsNode, 'caddy', true),
        ];
    }

    /** The same Metrics agent rule, sourced from another Metrics Node's address, as a relocation leaves it. */
    public function metricsAgentFromSource(UfwManagedRule $rule, string $source): UfwManagedRule
    {
        return $this->metricsRule($rule->shape->comment, $source, $rule->shape->destination, $rule->shape->port);
    }

    public function metricsService(Node $node, Node $metricsNode, string $kind, bool $allow): UfwManagedRule
    {
        $port = match ($kind) {
            'caddy' => ServiceMetricsConfigRenderer::CaddyPort,
            'fpm' => ServiceMetricsConfigRenderer::FpmPort,
            default => throw new \InvalidArgumentException('Unknown service metrics kind.'),
        };
        $action = $allow ? 'allow' : 'deny';
        $source = $allow ? $this->metricsExporterAddress($metricsNode) : 'any';
        $destination = $this->metricsExporterAddress($node);
        $comment = 'orbit:metrics-service-'.$kind.'-'.$action;

        return new UfwManagedRule(
            new UfwRuleShape($comment, $action, 'in', $source, $destination, $port, 'tcp', 'orbit', null, 'v4'),
            ['sudo', 'ufw', $action, 'in', 'on', 'orbit', 'proto', 'tcp', 'from', $source, 'to', $destination, 'port', $port, 'comment', $comment],
        );
    }

    /**
     * The seed listener of a CI Node (docs/reference/node-provisioning.md#the-seed-listener): the default's Node may reach the Incus
     * port on the WireGuard address, and every other source may not. Both go in front of `orbit:wireguard-members`, which admits every
     * port from every member, so the first match decides. A `$sender` of null gives the deny alone, which a removal deletes.
     *
     * @return array{allow: UfwManagedRule|null, deny: UfwManagedRule}
     */
    public function proofSeedListener(Node $node, ?Node $sender): array
    {
        $destination = $this->wireguardIp($node);
        $port = (string) ProofSeeds::ListenerPort;
        $rule = static fn (string $comment, string $action, string $source): UfwManagedRule => new UfwManagedRule(
            new UfwRuleShape($comment, $action, 'in', $source, $destination, $port, 'tcp', 'orbit', null, 'v4'),
            ['sudo', 'ufw', $action, 'in', 'on', 'orbit', 'proto', 'tcp', 'from', $source, 'to', $destination, 'port', $port, 'comment', $comment],
        );

        return ['allow' => $sender === null ? null : $rule('orbit:proof-seed', 'allow', $this->wireguardIp($sender)),
            'deny' => $rule('orbit:proof-seed-deny', 'deny', 'any')];
    }

    public function metricsGrafanaUpstream(Node $metricsNode, string $gatewayAddress): UfwManagedRule
    {
        if (filter_var($gatewayAddress, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException(
                'metrics.publication_address_invalid',
                'Metrics publication requires valid WireGuard IPv4 addresses.',
                409,
            );
        }

        return $this->metricsRule(
            MetricsFootprint::PublicationFirewallComment,
            $gatewayAddress,
            $this->metricsPublicationAddress($metricsNode),
            MetricsFootprint::PublicationPort,
        );
    }

    public function metricsGrafanaIsolation(Node $metricsNode): UfwManagedRule
    {
        $destination = $this->metricsPublicationAddress($metricsNode);

        return new UfwManagedRule(
            new UfwRuleShape(
                comment: MetricsFootprint::PublicationFirewallDenyComment,
                action: 'deny',
                direction: 'in',
                source: 'any',
                destination: $destination,
                port: MetricsFootprint::PublicationPort,
                protocol: 'tcp',
                inInterface: MetricsFootprint::WireGuardInterface,
                outInterface: null,
                family: 'v4',
            ),
            [
                'sudo',
                'ufw',
                'deny',
                'in',
                'on',
                MetricsFootprint::WireGuardInterface,
                'proto',
                'tcp',
                'from',
                'any',
                'to',
                $destination,
                'port',
                MetricsFootprint::PublicationPort,
                'comment',
                MetricsFootprint::PublicationFirewallDenyComment,
            ],
        );
    }

    private function rule(
        string $comment,
        string $port,
        ?string $destination = null,
        ?string $interface = null,
        bool $replacePort = false,
    ): UfwManagedRule {
        $destination ??= 'any';
        $on = $interface === null ? [] : ['on', $interface];

        return new UfwManagedRule(
            new UfwRuleShape(
                $comment,
                'allow',
                'in',
                'any',
                $destination,
                $port,
                'tcp',
                $interface,
                null,
                $destination === 'any' ? null : 'v4',
            ),
            [
                'sudo',
                'ufw',
                'allow',
                'in',
                ...$on,
                'proto',
                'tcp',
                'to',
                $destination,
                'port',
                $port,
                'comment',
                $comment,
            ],
            replacePort: $replacePort,
        );
    }

    private function metricsRule(
        string $comment,
        string $source,
        string $destination,
        string $port,
    ): UfwManagedRule {
        return new UfwManagedRule(
            new UfwRuleShape(
                comment: $comment,
                action: 'allow',
                direction: 'in',
                source: $source,
                destination: $destination,
                port: $port,
                protocol: 'tcp',
                inInterface: MetricsFootprint::WireGuardInterface,
                outInterface: null,
                family: 'v4',
            ),
            [
                'sudo',
                'ufw',
                'allow',
                'in',
                'on',
                MetricsFootprint::WireGuardInterface,
                'proto',
                'tcp',
                'from',
                $source,
                'to',
                $destination,
                'port',
                $port,
                'comment',
                $comment,
            ],
        );
    }

    private function metricsExporterAddress(Node $node): string
    {
        $address = $node->wireguard_ip;

        if (! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException(
                'metrics.exporter_address_invalid',
                "Node [{$node->name}] has no valid WireGuard IPv4 address.",
                409,
            );
        }

        return $address;
    }

    private function metricsPublicationAddress(Node $node): string
    {
        $address = $node->wireguard_ip;

        if (! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException(
                'metrics.publication_address_invalid',
                'Metrics publication requires valid WireGuard IPv4 addresses.',
                409,
            );
        }

        return $address;
    }

    private function wireguardIp(Node $node): string
    {
        if (! is_string($node->wireguard_ip) || $node->wireguard_ip === '') {
            throw new FirewallOperationException(
                step: 'host-firewall',
                errorCode: 'node.firewall_convergence_failed',
                message: "Node [{$node->name}] has no WireGuard address for a scoped firewall rule.",
            );
        }

        return $node->wireguard_ip;
    }
}
