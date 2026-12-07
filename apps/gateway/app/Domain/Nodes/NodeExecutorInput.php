<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\NodeBusAccess;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Models\Node;
use App\Models\NodeRole;

/**
 * The executor install for a managed Linux Node. Every executor serves proof, and its allowlist adds the families of the Node's roles.
 * Convergence uses the pinned delivery binary and Gateway keys (docs/reference/executor.md).
 */
final readonly class NodeExecutorInput
{
    public const string Binary = '/usr/local/libexec/orbit-executor';

    public const string RelayUser = 'orbit-executor-relay';

    /**
     * The restore pool's threads (ADR 0266): one pool per Node, sized by the swap device's queue depth, not the CPU count. 32 is the
     * measured size for the current Nodes' swap devices; the executor refuses fewer than 16.
     */
    public const int RestoreThreads = 32;

    /**
     * The families each role adds to the baseline, one line a family with its reason, so changes to different families never edit one
     * line. The sleep/wake/discard `power` family ships on app-dev; `clone` joins with its slice, and `app-prod` gets `power` when
     * ADR 0265 brings sleep to production.
     *
     * @var array<string, list<string>>
     */
    public const array RoleFamilies = [
        RoleName::AppDev->value => [
            // The Docker primitives (one container): Processes run as host Docker containers here.
            'docker',
            // The Git primitives (one ref fetched, one work tree's branch, one ref compared and set, one work tree read, one bundle
            // written, one commit graph read) that replace the Instance checkout and task sync actions, which run on app-dev only.
            'git',
            // The host-resource primitives (files, dotenv and JSON keys, access lists, trust, units, configuration sets, HTTP probes,
            // the host name) that the Route flows compose (ADR 0271, Actions that predate the rule): Route steps run here.
            'host',
            // The Incus primitives (instances, network ACLs, instance devices, storage volumes): Incus holds the instances here.
            'incus',
            'instance',
            'power',
            // Process start and stop and the Node-timer enable; app-prod joins in a later rollout.
            'process',
            'route',
        ],
        RoleName::Vpn->value => [
            // The private DNS records a VPN Node places.
            'dns',
            // The host-resource primitives the Route flows compose: Route steps run here too.
            'host',
        ],
        // An app-prod Node holds production homes and, in Incus, the serving release containers.
        RoleName::AppProd->value => [
            // A production clone's checkout; `env:sync` asks Git whether the serving release tracks `.env.testing`
            // (git.worktree.read).
            'git',
            // `env:import` reads an Instance's `.env` there through owner-guarded sealed file reads; a production clone writes its
            // account's files there.
            'host',
            // `env:import` checks the release container's identity (incus.instance.read).
            'incus',
            // A production clone's preview Route key and request.
            'route',
        ],
        // A services Node (a database, websocket or analytics role) answers the base inventory's typed reads: files, units and
        // probes (`host`) and its Docker containers (`docker`).
        RoleName::Database->value => [
            'docker',
            'host',
        ],
        RoleName::WebSocket->value => [
            'docker',
            'host',
        ],
        RoleName::Analytics->value => [
            'docker',
            'host',
        ],
        // Its host actions (the Grafana credential reset, the in-place prometheus.yml write) come from the Linux baseline.
        RoleName::Metrics->value => [
            // Prometheus and Grafana run in Docker, and promtool validates their configuration.
            'docker',
        ],
        // Its host actions come from the Linux baseline.
        RoleName::CiRunner->value => [
            // A CI runner's removal reads its Incus project and, with purge_data, removes it with its network and ACL.
            'incus',
        ],
    ];

    /**
     * The families every managed Linux Node enables, whatever its roles, one line a family with its reason.
     *
     * @var list<string>
     */
    public const array LinuxFamilies = [
        // The ufw primitives (`ufw.ensure_rule`, `ufw.rule.list`): `node:add` installs and enables ufw on every Linux Node
        // (`NodeBootstrapPackageCatalog::forNode`), and a firewall rule can name any Node, so the family does not depend on a role.
        'firewall',
        // The host-resource primitives: every eligible managed Linux Node can be a Metrics exporter member (its package, units, files
        // and pools), and the Metrics Node itself runs the Grafana credential reset, whatever their roles. node.role_remove reads and
        // withdraws a role's units, files and publications with them, on the departing Node and on every exporter member. Moving a
        // Node's firewall to Orbit's nftables table composes host primitives too (docs/reference/firewall-nftables.md#migration).
        'host',
        // Every managed Node runs signed proof orders.
        'proof',
    ];

    /**
     * The first agent delivery whose executor knows each newer family. An older executor refuses to start on an unknown family,
     * so the converge enables a family only once the pinned delivery has it.
     *
     * @var array<string, string>
     */
    public const array FamilySince = [
        'docker' => '0.42.0',
        'dns' => '0.18.0',
        'firewall' => '0.16.0',
        'git' => '0.42.0',
        'host' => '0.36.0',
        'incus' => '0.39.0',
        'instance' => '0.19.0',
        'process' => '0.31.0',
        'route' => '0.17.0',
    ];

    /** @return array<string,mixed>|null */
    public static function for(Node $node): ?array
    {
        if (! app(ManagedNodeEligibility::class)->allows($node)) {
            return null;
        }

        $roles = array_values($node->roles()->get()->map(static fn (NodeRole $assignment): RoleName => $assignment->role)->all());
        $keys = config('orbit.executor.public_keys');

        $delivery = app(AgentDelivery::class);
        $intent = self::intent((string) $node->id, $node->user, 'executor-'.AgentDelivery::key($node), $roles,
            $delivery->artifacts(), is_array($keys) ? array_values(array_filter($keys, is_string(...))) : [], $delivery->version());

        // The machine bus (ADR 0271): only the Gateway's address, and the guard that lets only root reach it. A Node holds no bus
        // credential; the Gateway admits it by its WireGuard address. Without the engine's key both files are removed, and the
        // executor serves its socket alone. On the Gateway's own host the guard also admits the Gateway's runtime user, whose
        // processes join with the Gateway's key; any other user there stays out.
        $guard = NodeBusAccess::guard(in_array(RoleName::Gateway, $roles, true) ? $node->user : null);

        // The recorded public half of the Node's database recipient key, or null before its first converge reported one. It is part
        // of the agent phase's digest, so a converge of a Node without a recorded key never skips the phase that makes and reports it.
        return [...$intent, 'unit' => self::unit($guard !== null), 'bus_url' => NodeBusAccess::url(),
            'bus_path' => NodeBusAccess::Path, 'bus_guard' => $guard, 'bus_guard_path' => NodeBusAccess::GuardPath,
            'database_recipient' => $node->executor_database_recipient,
            // The transient exec catalogue and the recorded transient recipient (docs/reference/executor.md#the-transient-recipient-key).
            // Both are in the agent phase's digest: a release that changes the catalogue, or a Node without a recorded recipient,
            // never skips the phase that installs the catalogue and makes and reports the key.
            ...self::transient($node)];
    }

    /** @return array{transient_catalogue:string,transient_catalogue_sha256:string,transient_recipient:string|null} */
    public static function transient(Node $node): array
    {
        // The fixed profiles every Node installs as /etc/orbit/executor/transient-profiles.json; RustScheduleRun certifies its digest.
        $catalogue = file_get_contents(resource_path('agent/schedule-transient-profiles.json'));
        if ($catalogue === false) {
            throw new \RuntimeException('The transient exec catalogue is unreadable.');
        }

        return ['transient_catalogue' => base64_encode($catalogue), 'transient_catalogue_sha256' => hash('sha256', $catalogue),
            'transient_recipient' => $node->executor_transient_recipient];
    }

    /**
     * @param  list<RoleName>  $roles
     * @param  array<string, array{sha256: string, path?: string, url?: string}>  $artifacts
     * @param  list<string>  $keys
     * @param  string  $version  The Cargo version of the pinned agent delivery.
     * @return array<string,mixed>
     */
    public static function intent(string $nodeId, string $user, string $artifactKey, array $roles, array $artifacts, array $keys, string $version): array
    {
        $families = self::LinuxFamilies;
        foreach ($roles as $role) {
            array_push($families, ...(self::RoleFamilies[$role->value] ?? []));
        }
        $families = array_values(array_filter(array_unique($families),
            static fn (string $family): bool => version_compare($version, self::FamilySince[$family] ?? '0.0.0', '>=')));
        sort($families);
        $artifact = $artifacts[$artifactKey] ?? null;
        // Rollout (docs/reference/executor.md#rollout): until the pinned delivery carries the executor and the Gateway pins a key,
        // the converge skips the install and records why. Nothing uses the executor before then. Once both are present the install
        // is required, and a wrong pin fails the converge.
        $skip = match (true) {
            $artifact === null => 'executor.release_missing',
            $keys === [] => 'executor.keys_missing',
            default => null,
        };
        $error = match (true) {
            $skip !== null => null,
            ! isset($artifact['url']) => 'executor.release_invalid',
            count($keys) > 2 => 'executor.keys_invalid',
            default => null,
        };

        return [
            'skip' => $skip,
            'plan_error' => $error,
            'path' => self::Binary,
            'url' => $artifact['url'] ?? null,
            'sha256' => $artifact['sha256'] ?? null,
            'relay_user' => self::RelayUser,
            'node' => $nodeId."\n",
            'enabled' => implode("\n", $families)."\n",
            'restore_threads' => self::RestoreThreads."\n",
            'gateway_keys' => implode("\n", $keys)."\n",
            'unit' => self::unit(),
            'sudoers' => "{$user} ALL=(".self::RelayUser.') NOPASSWD: '.self::Binary." relay\n",
        ];
    }

    /**
     * A plain service: systemd only starts the executor at boot and restarts it after a crash. With the machine bus, each start
     * first loads the bus guard, so the guard is in place whenever the executor can join the bus. A `posix.acl.ensure` tree order
     * holds one descriptor per path it changes until it ends, and Caddy's deny over a checkout changes every path below it,
     * vendor/ and node_modules/ included: the soft limit of 1,024 that systemd gives a service would refuse such a tree, so
     * the executor may keep 1,048,576 open.
     */
    public static function unit(bool $busGuard = false): string
    {
        return "[Unit]\nDescription=Orbit executor: Gateway-signed Node actions (ADR 0266)\n\n"
            ."[Service]\n".($busGuard ? 'ExecStartPre=/usr/sbin/nft -f '.NodeBusAccess::GuardPath."\n" : '')
            .'ExecStart='.self::Binary." serve\nRestart=always\nRestartSec=1\nStateDirectory=orbit/executor\nStateDirectoryMode=0700\nLimitNOFILE=1048576\n\n"
            ."[Install]\nWantedBy=multi-user.target\n";
    }
}
