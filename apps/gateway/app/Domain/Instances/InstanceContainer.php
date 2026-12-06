<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Instances\Environment\InstanceEnvironmentRenderer;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Proof\ProofSeeds;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\Routes\RoutePublication;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\ApplicationDirectory;
use App\Domain\Tasks\TaskKey;
use App\Domain\Tasks\TaskStart;
use App\Domain\WireGuard\Ipv4Subnet;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\MachineSoftware\InstanceFolders;
use App\Infrastructure\MachineSoftware\StaticPhpBuild;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\NativeSshExecutor;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\DatabaseConnection;
use App\Models\DatabaseConnectionTarget;
use App\Models\Instance;
use App\Models\InstanceNodeServiceTarget;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use App\Models\WebSocketAppTarget;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use RuntimeException;
use Throwable;

/**
 * The container of a development Instance (docs/reference/development-containers.md#lifecycle): its name, its address on the Node's
 * bridge, its ACL, the FrankenPHP unit and the paths the create and deploy flows use. The Project's default Instance runs no T3: it has
 * no `/etc/orbit/instance`. Every other Instance is a clone of the default's seed snapshot, with its own T3 port, the agent's files and
 * the instance file, so T3 starts there. The run's intent carries it as `container`, and a clone's part as `container.clone`.
 */
final readonly class InstanceContainer
{
    /** FrankenPHP listens on the container's bridge address; the Node's Caddy proxies the Route to it. */
    public const int WebPort = 8080;

    public const string Image = 'orbit-instance';

    /** The root disk size of every container but a nested-fleet default, and the smallest one that a default's setting may name. */
    public const string RootSize = '40GiB';

    public const string FrankenPhpUnit = 'orbit-frankenphp.service';

    public const string FrankenPhpConfig = '/etc/orbit/frankenphp.Caddyfile';

    public const string T3Unit = 't3.service';

    /** The proxy device that publishes a clone's T3 on the Node's WireGuard address, in NAT mode, so T3 sees the client's address. */
    public const string T3Device = 't3';

    /** The ports of the Node's WireGuard address that publish T3, one per clone. */
    public const int T3PortFirst = 3800;

    /** The description of the NIC ACL egress rule to an attached websocket app's private endpoint; `env:sync` withdraws a stale one by it. */
    public const string WebSocketEgressDescription = 'Orbit websocket app';

    public const int T3PortLast = 3999;

    /** The Node's WireGuard interface, where T3's clients come in. */
    public const string WireGuardInterface = 'orbit';

    /** T3's settings in a container, with the provider instances Orbit writes (self::clone). */
    public const string T3Settings = '/home/agent/.t3/userdata/settings.json';

    /** The file whose presence starts T3: the Instance, its Project and its URL. */
    public const string InstanceFile = '/etc/orbit/instance';

    /** The placeholder model key and the model origin, which T3's unit hands to Claude Code, Codex and Antigravity. */
    public const string ModelEnvironment = '/home/agent/.config/orbit/model.env';

    /**
     * The drop-in for T3's unit in a container with a T3: no default dependencies, so T3 starts after nftables, the local file systems,
     * the journal and the sysctl settings, not after `sysinit.target`, which udev's trigger holds about 0.6 s in a container. The image's
     * `After=network-online.target` stays: a drop-in cannot remove an ordering
     * (docs/reference/development-containers.md#t3-starts-with-the-copy). The unit itself stays as the image writes it.
     */
    public const string T3BootDropIn = '/etc/systemd/system/t3.service.d/10-orbit-boot.conf';

    /** The drop-in that sets T3's unit's `ExecStart` to the runtime's recorded server (ContainerServer::dropIn). */
    public const string ServerDropIn = '/etc/systemd/system/t3.service.d/20-orbit-server.conf';

    /**
     * The line after a clone's credential line on `clone-container`'s stdin; the model environment follows it. The copy's first boot then
     * starts T3 (docs/reference/development-containers.md#t3-starts-with-the-copy). Git's credential store skips the line and the rest.
     */
    public const string ModelEnvironmentFrame = '#orbit-model-environment';

    /**
     * The value in a JSON setting that its writers replace with the placeholder model key, `ORBIT_MODEL_KEY` of the model environment
     * they get through the vault: the clone script before a copy's first start and the agent part. The intent holds only this value,
     * as the model environment's `key_value`.
     */
    public const string ModelKeyValue = '#orbit-model-key';

    /** The runtime's Node.js in a container, which runs Orbit's T3 RPC helper of a task copy's turn. */
    public const string Node = InstanceHostIntent::RuntimeFolder.'/current/bin/node';

    /** The Claude Code efforts of a task copy's T3: one provider instance each (docs/reference/development-containers.md#turn-model-and-effort). */
    public const array ClaudeEfforts = ['low', 'medium', 'high', 'xhigh', 'max'];

    /** The Codex efforts of a task copy's T3, as gpt-6.1-sol advertises them: one provider instance each (docs/reference/development-containers.md#turn-model-and-effort). */
    public const array CodexEfforts = ['low', 'medium', 'high', 'xhigh', 'max', 'ultra'];

    /**
     * The Antigravity models of a task copy and the efforts `agy` offers each (docs/reference/development-containers.md#turn-model-and-effort).
     * The one Antigravity instance runs each catalog model with its thought_level option.
     */
    public const array AntigravityModels = [
        'gemini-4-neon' => ['low', 'medium', 'high', 'xhigh'],
        'gemini-4-hydrogen' => ['low', 'medium', 'high', 'xhigh'],
        'gemini-4-carbon' => ['low', 'medium', 'high'],
        'gemini-4-argon' => ['low', 'medium', 'high'],
        'gemini-3.8-flash' => ['low', 'medium', 'high'],
        'gemini-3.7-flash' => ['low', 'medium', 'high'],
        'gemini-3.6-flash' => ['low', 'medium', 'high'],
        'gemini-3.1-pro' => ['low', 'high'],
    ];

    /** The Conn Server's one Antigravity provider instance (RoutedAgentClients::containerInstances). */
    public const string AntigravityInstance = 'antigravity';

    /**
     * What a task copy's T3 can offer: the efforts of each provider, one provider instance per pair, as the copy's T3 settings hold
     * them. A copy offers the providers its runtime records (self::offered).
     *
     * @return array{claude: list<string>, codex: list<string>, antigravity: list<string>}
     */
    public static function copyProviders(): array
    {
        return ['claude' => self::ClaudeEfforts, 'codex' => self::CodexEfforts, 'antigravity' => self::antigravityEfforts()];
    }

    /**
     * Every effort of an Antigravity model (self::AntigravityModels), in the order the models list them.
     *
     * @return list<string>
     */
    public static function antigravityEfforts(): array
    {
        return array_values(array_unique(array_merge(...array_values(self::AntigravityModels))));
    }

    /**
     * Playwright keeps its browsers beside its own package, in `node_modules/playwright-core/.local-browsers`
     * (docs/reference/development-containers.md#playwright-browsers). The default's deploy steps run as `orbit` and a task
     * check runs as `agent`, so a per-user cache would be invisible to the check; the dependency folder is shared, comes with the
     * seed, and always holds the build of the Project's own Playwright version. And agent-browser opens the agent folder's one pinned
     * headless Chrome, the Conn Server's preview browser too (docs/reference/development-containers.md#agent-browser), so it never
     * downloads one. A default's deploy steps get both; a new clone gets them through its boot files. An existing container keeps what
     * it has.
     *
     * @return array<string, string>
     */
    public static function browserEnvironment(InstanceFolders $folders): array
    {
        return ['PLAYWRIGHT_BROWSERS_PATH' => '0', 'AGENT_BROWSER_EXECUTABLE_PATH' => self::headlessChrome($folders)];
    }

    /** The agent folder's pinned headless Chrome, in its unpacked part beside its support files: one browser for every agent and Conn. */
    public static function headlessChrome(InstanceFolders $folders): string
    {
        return InstanceHostIntent::AgentFolder.'/current/agent/chrome-headless-shell/'.$folders->agent['chrome-headless-shell']->bin['chrome-headless-shell'];
    }

    /** The boot files that give a new clone's units and login shells, the task check among them, the browser setting. */
    public const string BrowserUnitFile = '/etc/systemd/system.conf.d/91-orbit-browsers.conf';

    public const string BrowserShellFile = '/etc/profile.d/91-orbit-browsers.sh';

    public function __construct(private CurrentRecipe $recipes) {}

    public static function name(Instance $instance): string
    {
        return 'instance-'.$instance->id;
    }

    /**
     * The workspace's path on the Node, inside the container's root filesystem, in the Incus project its runtime records. It keeps
     * the Instance's checkout path unique on its Node; Orbit never works in it from the Node. An Instance without a runtime has no
     * container: its path names the normal project and only ever fails a comparison with a real checkout path.
     */
    public static function workspaceOnNode(Instance $instance): string
    {
        $project = $instance->runtime()->value('incus_project');

        return '/var/lib/incus/storage-pools/'.InstanceHostIntent::Pool.'/containers/'.(is_string($project) ? $project : InstanceHostIntent::Project).'_'.self::name($instance)
            .'/rootfs'.InstanceHostIntent::Workspace;
    }

    /**
     * Refuses a command that works on an Instance's checkout from its Node, for an Instance in a container: its workspace lives in the
     * container. Destroy, setup, the environment file, transfer and rename reach a container in later parts of the runtime.
     */
    public static function assertCheckout(Instance $instance): void
    {
        if ($instance->runtime()->exists()) {
            throw new ResourceOperationException('operation.kind_unavailable', 'This command does not reach an Instance in a container yet.', 503);
        }
    }

    /** The application's folder in the workspace: the Project root of a monorepo, else the workspace itself. */
    public static function application(Instance $instance): string
    {
        return ApplicationDirectory::resolve(InstanceHostIntent::Workspace, $instance->root ?? $instance->project->root);
    }

    /** The `.env` that Orbit writes, with the Instance's secrets: in the application's folder (development-containers.md#what-is-built). */
    public static function environmentFile(Instance $instance): string
    {
        return self::application($instance).'/.env';
    }

    /** The Node keeps a bare mirror of the Project's repository per Instance: Git runs there, never in the container. */
    public static function mirror(Instance $instance): string
    {
        return '/var/lib/orbit/instance-repositories/'.$instance->id.'.git';
    }

    /**
     * Reserves the container's runtime row: the lowest free guest address of the Node's bridge (the bridge keeps the first usable
     * address and the image build the last) and the shared folder versions the Node installs now. A clone also gets the next free
     * T3 port ({@see self::nextT3Port()}) and its container server, and names the default it copies; the default gets neither. A
     * task copy's server is the Conn Server; every other clone's is its Project's choice. A server whose program the recipe does not pin is refused before any record.
     */
    public function reserve(Instance $instance, Node $node, ?Instance $source = null): InstanceRuntime
    {
        $existing = InstanceRuntime::query()->where('instance_id', $instance->id)->first();
        if ($existing instanceof InstanceRuntime) {
            return $existing;
        }
        // The one placement decision, recorded once; a clone lives in the project its default's runtime records.
        $project = $instance->project()->firstOrFail();
        $placed = InstancePlacement::place($project, $node, true);
        $sourceRuntime = $source?->runtime()->firstOrFail();
        $incusProject = $sourceRuntime->incus_project ?? $placed;
        $folders = $this->folders();
        $bridge = Node::query()->whereKey($node->id)->value('instance_bridge');
        if (! is_string($bridge)) {
            throw new ResourceOperationException('instance.host_unavailable', 'The Node has no Instance bridge yet: converge its app-dev role first.', 409);
        }
        [$gateway, $last] = Ipv4Subnet::from($bridge)->usableRange();
        $taken = InstanceRuntime::query()->where('node_id', $node->id)->pluck('bridge_address')->all();
        $address = null;
        for ($candidate = (int) ip2long($gateway) + 1; $candidate < (int) ip2long($last); $candidate++) {
            if (! in_array(long2ip($candidate), $taken, true)) {
                $address = long2ip($candidate);
                break;
            }
        }
        if ($address === null) {
            throw new ResourceOperationException('instance.host_unavailable', 'The Node\'s Instance bridge has no free address.', 409);
        }
        $port = null;
        $server = null;
        // Every Instance but the default runs a server: a clone, and a checkout Instance that moved into a container. A task copy
        // always runs the Conn Server; the Project's setting chooses it for every other one.
        if ($instance->name !== 'default') {
            $server = $instance->task_workspace_owner_id !== null ? ContainerServer::Conn : $project->container_server;
            $server->assertPinned($folders);
            $port = self::nextT3Port($node);
        }
        $plan = InstanceFolderPlan::for($folders, InstanceFolderPlan::shift($node));

        return InstanceRuntime::query()->create([
            'instance_id' => $instance->id, 'node_id' => $node->id, 'incus_project' => $incusProject,
            'container_name' => self::name($instance), 'bridge_address' => $address, 't3_port' => $port, 'container_server' => $server,
            'runtime_version' => $plan['runtime']['version'], 'agent_version' => $plan['agent']['version'],
            'clone_source_instance_id' => $source?->id, 'power_state' => InstanceRuntimePowerState::Stopped,
            // A new nested-fleet default gets an inner volume, and a copy of a default with one gets its own copy of it; every other
            // runtime records none (docs/reference/development-containers.md#the-inner-volume). An existing default gets the same name
            // later only through its conversion (InstanceInnerVolumeCommand).
            'inner_volume' => ($source === null && $instance->name === DefaultInstanceName::Name && $incusProject === InstancePlacement::NestedProject)
                || $sourceRuntime?->inner_volume !== null ? NestedFleetInnerVolume::name(self::name($instance)) : null,
            // A copy takes its default's map size, which its seed's inner fleet was made for; a new nested-fleet default the full size
            // until its conversion (docs/reference/development-containers.md#the-id-map-size).
            'idmap_size' => $incusProject === InstancePlacement::NestedProject ? ($sourceRuntime->idmap_size ?? InstanceHostIntent::TaskPlaceIds) : null,
        ]);
    }

    /**
     * The first free T3 port after the last one the Node gave, wrapping from 3999 to 3800, recorded as the Node's last. A port that a
     * destroy freed comes back only after every other free port, so a client that saved the old server under that address does not
     * meet a new server there at once (development-containers.md#prepare-a-node).
     */
    private static function nextT3Port(Node $node): int
    {
        $taken = array_map(ValidatedData::integer(...), InstanceRuntime::query()->where('node_id', $node->id)->whereNotNull('t3_port')->pluck('t3_port')->all());
        $last = Node::query()->whereKey($node->id)->value('t3_port_last');
        $last = is_numeric($last) ? (int) $last : null;
        $after = $last !== null && $last >= self::T3PortFirst && $last < self::T3PortLast ? $last + 1 : self::T3PortFirst;
        // `range()` counts down when its end is below its start, so the wrapped part is empty when the order starts at 3800.
        $order = [...range($after, self::T3PortLast), ...($after > self::T3PortFirst ? range(self::T3PortFirst, $after - 1) : [])];
        $port = array_first(array_diff($order, $taken))
            ?? throw new ResourceOperationException('instance.host_unavailable', 'The Node has no free T3 port.', 409);
        Node::query()->whereKey($node->id)->update(['t3_port_last' => $port]);

        return $port;
    }

    /** A web-serving Project needs its PHP version, and the runtime folder its static build: FrankenPHP serves it. */
    public function assertPhp(Project $project): void
    {
        $version = $project->php_version;
        if (! $project->type->isWebServing()) {
            return;
        }
        if (! is_string($version)) {
            throw new ResourceOperationException('project.source_defaults_incomplete', "App [{$project->slug}] has no PHP version for FrankenPHP to serve.", 422);
        }
        if (($this->folders()->php[$version]->artifact ?? null) === null) {
            throw new ResourceOperationException('instance.host_unavailable', "The runtime folder has no static PHP {$version} build.", 409);
        }
    }

    /**
     * The `container` section of a create or deploy intent. A deployment run sets `commit` when the deployment pins one. `$database`
     * is the Instance's database on a Database server, which the container reaches through its own rules.
     *
     * @return array<string, mixed>
     */
    public function intent(Instance $instance, InstanceRuntime $runtime, ?DatabaseConnection $database = null, string $branch = '', ?string $url = null): array
    {
        $admittedAt = (int) now()->format('Uu');
        $instance->loadMissing(['project', 'node.roles']);
        $project = $instance->project;
        $workspace = InstanceHostIntent::Workspace;
        $application = self::application($instance);
        $gateway = Ipv4Subnet::from(ValidatedData::string($instance->node->instance_bridge))->usableRange()[0];
        $environment = InstanceImage::environment($gateway);
        $mail = app(DevelopmentMail::class)->forInstance($instance);
        $nodeServices = InstanceNodeServiceTargets::endpoints($instance);
        // Only a container in the nested project holds an inner fleet; its own CLI reaches the nested Gateway without the proxy.
        $nestedFleet = $runtime->incus_project === InstancePlacement::NestedProject;
        $access = $this->targetAccesses($instance, $runtime, $database, $mail, $nodeServices);
        $privateNames = self::privateNames($access)['private_names'] ?? [];
        $proxy = InstanceNodeServiceTargets::proxyEnvironment($gateway, $nodeServices, $nestedFleet, $privateNames);
        // One rule for Node services, an inner fleet and private names alike: a value other than the base is written into the container.
        $ownProxy = $proxy !== InstanceNodeServiceTargets::proxyEnvironment($gateway, [], false, []);
        $environment = [...$environment, ...$proxy];
        $clone = $runtime->t3_port === null ? null : $this->clone($instance, $runtime, $gateway, $url, $proxy, $ownProxy);
        ['vite' => $vitePort, 'server' => $devServerPort] = app(ContainerProcesses::class)->ports($instance);
        $webConfig = $this->webConfig($instance, $runtime);
        $innerVolume = $runtime->inner_volume === null ? null : app(NestedFleetInnerVolume::class)->intent($runtime->node_id, $runtime->inner_volume);

        return [
            'instance_id' => $instance->id, 'project' => $runtime->incus_project, 'name' => $runtime->container_name,
            // The Incus name above is the machine key; the machine presents this name as its hostname and as T3's label.
            'machine_name' => InstanceMachineName::intent($instance),
            'config' => ['limits.cpu' => '4', 'limits.memory' => '8GiB', 'limits.processes' => '4096',
                ...InstancePlacement::config($runtime->incus_project, $runtime->idmap_size),
                ...(! $ownProxy && ! isset($clone['proxy_environment']) ? []
                    : array_combine(array_map(static fn (string $key): string => 'environment.'.$key, ['NO_PROXY', 'no_proxy']), array_values($proxy)))],
            'root_disk_pool' => InstanceHostIntent::Pool, 'root_disk_size' => self::rootSize($instance, $runtime),
            // A runtime recorded in the nested-fleet project starts from the nested-fleet image; every other one from the normal image.
            'image' => $runtime->incus_project === InstancePlacement::NestedProject ? InstanceImage::NestedAlias : self::Image,
            'address' => $runtime->bridge_address, 'network' => InstanceHostIntent::Network,
            ...($runtime->incus_project === InstancePlacement::NestedProject
                ? ['allowed_devices' => $this->allowedDevices($instance, $runtime), 'club_key' => NestedFleetClubKey::intent()] : []),
            // Only a runtime that records an inner volume names it; absent, every step keeps the directory pool of Instance 2454.
            ...($innerVolume === null ? [] : ['inner_volume' => $innerVolume]),
            // The proof default's seed that a CI Node holds: its retake keeps it as the base of the next seed copy.
            ...(($base = app(ProofSeeds::class)->base($instance, $runtime)) === null ? [] : ['seed_base' => $base]),
            // The proof default's deployment holds its seed before it retakes it, so no seed copy pushes it meanwhile.
            ...(app(ProofSeeds::class)->sends($instance, $runtime) ? ['seed_hold' => true] : []),
            'acl' => $runtime->container_name, 'nic_acl' => InstanceHostIntent::NicAcl,
            'bridge_cidr' => ValidatedData::string(Node::query()->whereKey($runtime->node_id)->value('instance_bridge')),
            'bridge_admitted_at' => $admittedAt,
            'bridge_endpoints' => self::bridgeEndpoints($access),
            // The common NIC ACL keeps the ways to the model forwarder and egress proxy; this one lets the Node's Caddy reach
            // FrankenPHP, a clone's T3 clients reach T3, and the container reach each attached target.
            'acl_rules' => ['description' => 'Orbit Instance '.$instance->id,
                'egress' => [...array_map(static fn (array $target): array => [...self::egressRule($target),
                    ...(($target['node_service'] ?? false) ? ['description' => 'Orbit Node service:'.$target['port']]
                        : (isset($target['description']) ? ['description' => $target['description']]
                        : ($mail !== null && $target['host'] === $mail['host'] && $target['port'] === $mail['port']
                            ? ['description' => 'Orbit development SMTP'] : [])))], $access),
                    // A clone with its own site also reaches its own development ports, through the dev-port table's bridge redirect.
                    ...(self::ownSite($access) === [] ? [] : [InstanceOwnSite::nicEgress($instance->node)])],
                'ingress' => [['action' => 'allow', 'source' => $gateway.'/32', 'protocol' => 'tcp',
                    'destination_port' => (string) self::WebPort, 'state' => 'enabled'],
                    ...($vitePort === null ? [] : [['action' => 'allow', 'source' => $gateway.'/32', 'protocol' => 'tcp',
                        'destination_port' => (string) $vitePort, 'state' => 'enabled']]),
                    ...($clone === null ? [] : [['action' => 'allow', 'protocol' => 'tcp', 'destination_port' => (string) InstanceHostIntent::T3Port, 'state' => 'enabled']]),
                    // An agent's development servers: only the Node's Caddy reaches them, and it serves them only on a private Route.
                    ...($this->servesDevPorts($instance, $runtime) ? [['action' => 'allow', 'source' => $gateway.'/32', 'protocol' => 'tcp',
                        'destination_port' => InstanceDevPorts::First.'-'.InstanceDevPorts::Last, 'state' => 'enabled']] : [])]],
            // UFW on the Node, under one comment prefix per Instance, so its removal takes them all.
            'firewall' => [...($clone === null ? [] : $this->t3Firewall($instance, $runtime)), ...array_column($access, 'rule')],
            'mirror' => self::mirror($instance), 'repository' => $project->repositoryUrl(),
            'protocols' => ValidatedData::stringList(config('orbit.git.checkout_protocols', ['https'])),
            'branch' => $branch !== '' ? $branch : ValidatedData::string($project->default_branch), 'commit' => null,
            'workspace' => $workspace, 'environment_file' => self::environmentFile($instance),
            // The workspace's group, and the uid whose entries root's workspace pass gives to `agent` (ADR 0268, second amendment): the
            // stock `www-data` in a normal container; `work` and `orbit` in a nested-fleet one, whose inner fleet writes the checkout as them.
            'workspace_ids' => $nestedFleet ? ['group' => InstanceHostIntent::WorkGid, 'writer' => InstanceHostIntent::OrbitUid]
                : ['group' => InstanceHostIntent::AppGid, 'writer' => InstanceHostIntent::AppUid],
            // Root's swap file of the app account, which each path writes when missing or different and runs first (InstanceImage::appAccount).
            'app_account' => InstanceImage::appAccount(),
            // The deploy commands' whole environment: the home of `agent`, the workspace's owner who runs them (ADR 0268), the runtime
            // folder with the Project's PHP first, the Vite+ home and the egress proxy (docs/reference/development-containers.md#egress-and-dns),
            // and the Playwright browser folder.
            'environment' => ['HOME=/home/agent', 'USER=agent', 'LOGNAME=agent', 'PATH='.self::path($project),
                ...array_map(static fn (string $name, string $value): string => "{$name}={$value}", array_keys($environment), $environment),
                ...self::assignments(self::browserEnvironment($this->folders()))],
            ...($nodeServices === [] ? [] : ['node_services' => $nodeServices]),
            ...self::privateNames($access),
            // The units and login shells read it from the one guest writer at their next start (instance_node_services.py `proxy`).
            ...($ownProxy ? ['proxy_environment' => $proxy] : []),
            'mail' => $mail,
            'mail_units' => $mail === null ? [] : app(DevelopmentMail::class)->units($mail),
            'units' => $this->units($instance, $runtime, $application, $devServerPort),
            'web_config' => $webConfig,
            // The power helper's readiness target (docs/reference/prepared-restore.md#the-power-helper): only a container with a web unit has one.
            'web_port' => $webConfig === null ? null : self::WebPort,
            // `php` on every PATH in the container is the Project's static build, so `composer` runs for `agent` and `orbit` alike.
            'php' => $this->php($project),
            // Only the PHP CLI reads it, so the FrankenPHP server never loads PCOV; null removes Orbit's file.
            'php_cli_ini' => $this->phpCliIni($project),
            'clone' => $clone,
            // The Project's development Processes; a deployment's new seed restarts the running ones on the new commit.
            'processes' => app(ContainerProcesses::class)->units($instance),
        ];
    }

    /**
     * The root disk size: the Gateway setting for a nested-fleet default, whose quota also counts the seeds its copies pin; 40GiB for
     * every other container, a copy among them (docs/reference/development-containers.md#the-root-disk).
     */
    public static function rootSize(Instance $instance, InstanceRuntime $runtime): string
    {
        if ($instance->name !== DefaultInstanceName::Name || $runtime->incus_project !== InstancePlacement::NestedProject) {
            return self::RootSize;
        }
        $size = config('instances.nested_default_root_size');
        if (! is_string($size) || preg_match('/^[1-9][0-9]*GiB$/', $size) !== 1 || (int) $size < (int) self::RootSize) {
            throw new ResourceOperationException('instance.nested_root_size_invalid',
                'ORBIT_INSTANCES_NESTED_DEFAULT_ROOT_SIZE must be a size in GiB of at least '.self::RootSize.', such as 80GiB.', 503);
        }

        return $size;
    }

    /**
     * The exact effective devices that the start guard of a nested-fleet container permits: its root disk, NIC, the two read-only
     * shared folders, a clone's T3 proxy and the disk of an inner volume (docs/reference/development-containers.md#the-container).
     *
     * @return array<string, array<string, string>>
     */
    private function allowedDevices(Instance $instance, InstanceRuntime $runtime): array
    {
        return [
            'root' => ['type' => 'disk', 'path' => '/', 'pool' => InstanceHostIntent::Pool, 'size' => self::rootSize($instance, $runtime)],
            'eth0' => ['type' => 'nic', 'name' => 'eth0', 'network' => InstanceHostIntent::Network,
                'ipv4.address' => $runtime->bridge_address, 'security.port_isolation' => 'true',
                'security.acls' => InstanceHostIntent::NicAcl.','.$runtime->container_name,
                'security.acls.default.egress.action' => 'reject', 'security.acls.default.ingress.action' => 'reject',
                ...InstanceHostIntent::NicFilters],
            'orbit-runtime' => InstanceFolderPlan::device(InstanceHostIntent::RuntimeFolder, $instance->node),
            'orbit-agent' => InstanceFolderPlan::device(InstanceHostIntent::AgentFolder, $instance->node),
            ...($runtime->t3_port === null ? [] : [self::T3Device => ['type' => 'proxy',
                'listen' => 'tcp:'.ValidatedData::string($instance->node->wireguard_ip).':'.$runtime->t3_port,
                'connect' => 'tcp:'.$runtime->bridge_address.':'.InstanceHostIntent::T3Port, 'nat' => 'true']]),
            ...NestedFleetInnerVolume::allowedDevice($runtime),
        ];
    }

    /** The Project's `php` in the runtime folder, through `current`, or null when the Project has no PHP version the folder holds. */
    private function php(Project $project): ?string
    {
        $build = $this->phpBuild($project);

        return $build === null ? null : InstanceHostIntent::RuntimeFolder.'/current/php/'.$build->version.'/'.StaticPhpBuild::Bin['php'];
    }

    /**
     * The CLI-only `php-cli.ini` of the Project's PHP: one `extension=` line for each CLI-only extension of its static build, such as
     * PCOV, through `current`. Null when the Project has no PHP version the folder holds, or its build has no CLI-only extension
     * (docs/reference/php-runtime.md#pcov-in-the-cli-only).
     */
    private function phpCliIni(Project $project): ?string
    {
        $build = $this->phpBuild($project);
        if ($build === null || $build->cliExtensions === []) {
            return null;
        }

        return implode('', array_map(static fn (string $name): string => 'extension='.InstanceHostIntent::RuntimeFolder.'/current/php/'
            .$build->version."/modules/{$name}.so\n", $build->cliExtensions));
    }

    /** The Project's static PHP build, or null when the Project has no PHP version or the runtime folder does not hold it yet. */
    private function phpBuild(Project $project): ?StaticPhpBuild
    {
        $version = $project->php_version;
        $build = is_string($version) ? ($this->folders()->php[$version] ?? null) : null;

        return $build?->artifact === null ? null : $build;
    }

    /**
     * The placeholder model key and the model origin for T3's unit, which hands them to Claude Code and Codex. The Conn Server also
     * gets the origin as Antigravity's Gemini endpoint and hands Antigravity the key from its provider instance; stock T3 gets no such
     * endpoint, as its own Antigravity driver would send a personal key there. It goes to the run
     * through the vault: the key is fixed, but it is still a key. A task copy also gets a new copy key and the origin of its Orbit
     * routes on the same forwarder (docs/reference/development-containers.md#the-copy-key); writing it replaces the copy's older key.
     * Every clone also gets a new GitHub key and the origin of its one GitHub token route, which its refresher reads
     * (docs/reference/development-containers.md#github-read-token); writing it replaces the container's older key.
     */
    public function modelEnvironment(InstanceRuntime $runtime, string $key): string
    {
        $origin = 'http://'.Ipv4Subnet::from(ValidatedData::string(Node::query()->whereKey($runtime->node_id)->value('instance_bridge')))->usableRange()[0]
            .':'.InstanceHostIntent::ModelForwarderPort;
        $copy = Instance::query()->whereKey($runtime->instance_id)->value('task_workspace_owner_id') === null ? ''
            : 'ORBIT_COPY_KEY='.TaskKey::mint($runtime)."\nORBIT_COPY_API={$origin}".TaskKey::Path."\n";

        $github = 'ORBIT_GITHUB_KEY='.InstanceGitHubKey::mint($runtime)."\nORBIT_GITHUB_API={$origin}".InstanceGitHubKey::Path."\n";

        $gemini = $runtime->container_server === ContainerServer::Conn ? app(RoutedAgentClients::class)->containerGeminiEnvironment($origin) : '';

        $claude = '';
        foreach (app(RoutedAgentClients::class)->claudeEnvironment($origin, $key) as $name => $value) {
            $claude .= "{$name}={$value}\n";
        }

        return "{$claude}{$gemini}ORBIT_MODEL_KEY={$key}\n{$copy}{$github}"
            ."CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\nDISABLE_TELEMETRY=1\nDISABLE_ERROR_REPORTING=1\n";
    }

    /**
     * The part of the intent of an Instance with T3: T3's published port and the files the agent and T3 need, and for a clone the
     * default's container and seed snapshot it copies. A checkout Instance that moved in copies none. The model key is not here: it
     * comes through the vault. `$proxy` is the container's composed proxy value; `$ownProxy` says it is not the image's base.
     *
     * @param  array<string, string>  $proxy
     * @return array<string, mixed>
     */
    private function clone(Instance $instance, InstanceRuntime $runtime, string $gateway, ?string $url, array $proxy, bool $ownProxy): array
    {
        $source = $runtime->clone_source_instance_id === null ? null
            : InstanceRuntime::query()->where('instance_id', $runtime->clone_source_instance_id)->firstOrFail();
        $node = Node::query()->findOrFail($runtime->node_id);
        $seed = $source === null ? null : TaskStart::seed($source, $node);
        // The seed carries the default's proxy bypass: a remote Node service host, or the private name of its websocket app.
        $resetProxy = $source !== null && (InstanceNodeServiceTarget::query()->where('instance_id', $source->instance_id)
            ->where('node_id', '!=', $source->node_id)->exists()
            || WebSocketAppTarget::query()->where('instance_id', $source->instance_id)->whereNull('route_id')->exists());
        $project = $instance->project;
        $agent = InstanceHostIntent::AgentUid;
        $workspace = InstanceHostIntent::Workspace;
        $note = InstanceHostIntent::AgentFolder.'/current/notes/'.InstanceNotes::for($project->type).'.md';
        $codex = self::codexConfig($gateway);
        $providers = app(RoutedAgentClients::class)->containerInstances($instance->task_workspace_owner_id !== null,
            $runtime->server() === ContainerServer::Conn, self::ModelKeyValue);

        return [
            // The seed of the copy's own Node (TaskStart::seed): the default's pair on its Node, else that Node's seed holder. A new
            // branch at the seed's commit comes from the seed's own repository, so the clone names no mirror of the default: a CI Node
            // keeps none (docs/reference/development-containers.md#create).
            ...($seed === null ? [] : ['source' => $seed['source'], 'snapshot' => $seed['snapshot'], 'seed_commit' => $seed['seed_commit'],
                // The seed's inner volume, whose snapshot of the seed's name the copy's own volume starts from.
                ...($seed['inner_volume'] === null ? [] : ['inner_volume' => $seed['inner_volume']])]),
            // A task copy starts from its start commit alone: the checkout drops the default's modified and untracked files
            // (docs/reference/development-containers.md#a-task-copy-starts-clean). Every other clone keeps the default's tree, and no key.
            ...($source !== null && $instance->task_workspace_owner_id !== null ? ['clean_workspace' => true] : []),
            // A clone of a nested-fleet default starts the fleet it copied: on the engine its create waits for it (InstanceCreateEngineFlow).
            ...(NestedFleetIntent::cloneKeepsFleet($instance, $runtime) ? ['fleet' => true] : []),
            't3' => ['port' => $runtime->t3_port, 'listen' => ValidatedData::string($node->wireguard_ip), 'device' => self::T3Device,
                'title' => $project->name ?: $project->slug,
                'unit' => self::T3Unit, 'internal_port' => InstanceHostIntent::T3Port, 'ready_seconds' => 30,
                'url' => 'http://'.$node->wireguard_ip.':'.$runtime->t3_port, 'label' => $project->slug.' / '.$instance->name,
                't3' => $runtime->server()->program(), 'version_pattern' => $runtime->server()->versionPattern(), 'project_mark' => '/home/agent/.config/orbit/t3-project', 'condition' => self::InstanceFile],
            'model_environment' => ['path' => self::ModelEnvironment, 'uid' => $agent, 'gid' => $agent, 'mode' => '0600', 'frame' => self::ModelEnvironmentFrame,
                'key_value' => self::ModelKeyValue],
            // The value the clone script writes into the copy's proxy drop-ins before its first start (instance_node_services.py
            // `proxy-files`): the composed one, with the copy's private names and a nested fleet's inner fleet. A copy of a default with a
            // Node service elsewhere gets it even at the base, so that host goes. Absent, the seed's drop-ins stay.
            ...($ownProxy || $resetProxy ? ['proxy_environment' => $proxy] : []),
            // The container phase writes these before a copy's first start, so its first boot, T3 included, reads them: the files every
            // container needs, which a seed taken before them lacks. A container that a migrate builds from the image has the files already.
            // The machine-info file is one of them: T3's first start reads its label from it (InstanceMachineName).
            ...($source === null ? [] : ['boot_files' => [...self::bootFiles($this->folders()), InstanceMachineName::bootFile($instance)]]),
            // `before_start`: the files T3 and its providers read at its start. The container phase writes them before the copy's first start, with the
            // model environment, and the file T3's unit waits for last; the agent part finds them in place.
            'files' => [
                ['path' => self::InstanceFile, 'before_start' => true, 'uid' => 0, 'gid' => 0, 'mode' => '0644', 'content' => "# Managed by Orbit.\n"
                    ."ORBIT_INSTANCE_ID={$instance->id}\nORBIT_INSTANCE={$instance->name}\nORBIT_PROJECT={$project->slug}\n"
                    ."ORBIT_PROJECT_ID={$project->id}\nORBIT_PROJECT_NAME=".InstanceEnvironmentRenderer::quote(str_replace(["\r", "\n"], ' ', $project->name))."\n"
                    ."ORBIT_NODE={$node->name}\nORBIT_URL=".($url ?? '')."\n"
                    // The Laravel application's folder, where `laravel-lsp-root` starts the language server (InstanceFolderPlan::LaravelLspRoot).
                    .($instance->source_is_laravel === true ? 'ORBIT_APPLICATION='.InstanceEnvironmentRenderer::quote(self::application($instance))."\n" : '')
                    .($this->servesDevPorts($instance, $runtime) ? 'ORBIT_DEV_PORTS='.InstanceDevPorts::First.'-'.InstanceDevPorts::Last."\n"
                        .'ORBIT_DEV_PORTS_TAKEN='.implode(',', app(InstanceDevPorts::class)->excluded($node))."\n" : '')],
                ['path' => '/home/agent/.codex/config.toml', 'before_start' => true, 'uid' => $agent, 'gid' => $agent, 'mode' => '0600', 'content' => $codex],
                ['path' => '/home/agent/.claude.json', 'before_start' => true, 'uid' => $agent, 'gid' => $agent, 'mode' => '0600', 'json' => ['hasCompletedOnboarding' => true]],
                // A task copy's turns pick their effort through these instances: stock T3's CLI takes none. Only the Conn Server has
                // the Antigravity driver.
                ['path' => self::T3Settings, 'before_start' => true, 'uid' => $agent, 'gid' => $agent, 'mode' => '0600', 'json' => ['linkedEnvironmentsEnabled' => true,
                    ...($providers === [] ? [] : ['providerInstances' => $providers])]],
                // No default dependencies, and the runtime's recorded server; the Node converge keeps both current (t3DropIns).
                ...array_map(static fn (array $file): array => ['path' => $file['path'], 'before_start' => true, 'uid' => 0, 'gid' => 0, 'mode' => $file['mode'],
                    'content' => $file['content']], self::t3DropIns($runtime, $this->folders())),
            ],
            // A checkout that moved into a container links the agents' instructions to the note of the Project's type, which states facts
            // about the container only. A clone writes none: it inherits the agent folder and its links from the default's seed
            // (docs/reference/development-containers.md#agent-instructions).
            'links' => $source === null
                ? [['path' => '/home/agent/.claude/CLAUDE.md', 'target' => $note], ['path' => '/home/agent/.codex/AGENTS.md', 'target' => $note]]
                : [],
        ];
    }

    /** Codex's settings in a container with a T3: the Node's model forwarder as its one provider, and the workspace trusted. */
    private static function codexConfig(string $gateway): string
    {
        $workspace = InstanceHostIntent::Workspace;

        $provider = '';
        foreach (app(RoutedAgentClients::class)->codexProvider("http://{$gateway}:".InstanceHostIntent::ModelForwarderPort, 'ORBIT_MODEL_KEY') as $field => $value) {
            $provider .= $field.' = '.(is_bool($value) ? ($value ? 'true' : 'false') : '"'.$value.'"')."\n";
        }

        return "check_for_update_on_startup = false\nmodel_provider = \"orbit\"\n\n[model_providers.orbit]\n{$provider}"
            ."\n[projects.\"{$workspace}\"]\ntrust_level = \"trusted\"\n";
    }

    /**
     * The digest of the services part that a clone shares with its default's seed: PHP's runtime settings and CLI file, as the guest
     * program writes them. The default's seed records it in its manifest; a clone whose own digest matches, and that has no Process,
     * unit or web config of its own, finds that part done (docs/reference/development-containers.md#complete-a-clone).
     *
     * @param  array<string, mixed>  $container
     */
    public static function servicesDigest(array $container): string
    {
        return hash('sha256', json_encode(['guest' => (new CloneStage)->guestDigest(), 'php' => ($container['php'] ?? null) !== null,
            'php_cli_ini' => $container['php_cli_ini'] ?? null], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }

    /**
     * The files that every clone of this default gets, in the items of the executor's `instance.prepare`: the boot and trust files,
     * Codex's settings for the default's Node, T3's drop-ins for the Conn Server (a task copy's server), the agent folder with the
     * Project's instructions, and its links. The default's seed phase places them before the seed and records the seed's manifest, so
     * a clone places only what differs (swamp/ansible/instance_seed_files.py); the agent folder and its links a clone only inherits, and
     * places none (docs/reference/development-containers.md#agent-instructions). Per-copy files stay with the clone: its identity, model
     * key, settings with providers, proxy bypass and Instance file.
     *
     * `$agentFolder`: the agent folder that a caller in its own transaction read before it (seedAgentFolder); null reads it here.
     *
     * @param  list<array<string, mixed>>|null  $agentFolder
     * @return list<array<string, mixed>>
     */
    public function seedFiles(Instance $default, InstanceRuntime $runtime, ?array $agentFolder = null): array
    {
        $folders = $this->folders();
        $gateway = Ipv4Subnet::from(ValidatedData::string(Node::query()->whereKey($runtime->node_id)->value('instance_bridge')))->usableRange()[0];
        $agent = InstanceHostIntent::AgentUid;
        $items = [];
        foreach (self::bootFiles($folders) as $file) {
            $items[] = match (true) {
                isset($file['source']) => ['trust' => array_intersect_key($file, array_flip(['source', 'path', 'hash_directory', 'uid', 'gid', 'mode']))],
                isset($file['entry']) => ['nss' => array_intersect_key($file, array_flip(['home', 'directories', 'path', 'entry', 'uid', 'gid', 'mode',
                    'directory_mode', 'library', 'version']))],
                // A seed of an older image may lack a boot file's folder, such as `timers.target.d`.
                default => ['file' => ['path' => $file['path'], 'uid' => $file['uid'], 'gid' => $file['gid'], 'mode' => $file['mode'], 'content' => $file['content'],
                    'parents' => true]],
            };
        }
        // The GitHub token's program, which the boot files leave out for the clone intent's size; the seed passes it on to each copy.
        $program = array_values(array_filter(InstanceImage::shared(), static fn (array $file): bool => $file['path'] === InstanceImage::GitHubToken))[0];
        $items[] = ['file' => ['path' => $program['path'], 'uid' => $program['uid'], 'gid' => $program['gid'], 'mode' => $program['mode'],
            'content' => $program['content'], 'parents' => true]];
        $items[] = ['file' => ['path' => '/home/agent/.codex/config.toml', 'uid' => $agent, 'gid' => $agent, 'mode' => '0600', 'content' => self::codexConfig($gateway),
            'parents' => true]];
        $conn = (new InstanceRuntime)->forceFill(['container_server' => ContainerServer::Conn]);
        foreach (self::t3DropIns($conn, $folders) as $file) {
            $items[] = ['file' => ['path' => $file['path'], 'uid' => 0, 'gid' => 0, 'mode' => $file['mode'], 'content' => $file['content'], 'parents' => true]];
        }
        $items = [...$items, ...($agentFolder ?? $this->seedAgentFolder($default->project))];
        foreach (InstanceAgentInstructions::links() as $link) {
            $items[] = ['link' => [...$link, 'owner' => ['uid' => $agent, 'gid' => $agent]]];
        }

        return $items;
    }

    /**
     * The `sockets.target.wants` links of a container's mail sockets (DevelopmentMail::units), as `instance.prepare` items. The seed's
     * manifest records the ones the default holds on disk after its mail setup (instance_seed_files.py), so a clone of that seed finds
     * them held (docs/reference/development-containers.md#the-seed-manifest).
     *
     * @param  list<mixed>  $mailUnits
     * @return list<array{link: array{path: string, target: string, owner: array{uid: int, gid: int}}}>
     */
    public static function mailWantsLinks(array $mailUnits): array
    {
        $links = [];
        foreach ($mailUnits as $raw) {
            $name = ValidatedData::string(ValidatedData::object($raw)['name']);
            if (str_ends_with($name, '.socket')) {
                $links[] = ['link' => ['path' => '/etc/systemd/system/sockets.target.wants/'.$name, 'target' => '/etc/systemd/system/'.$name,
                    'owner' => ['uid' => 0, 'gid' => 0]]];
            }
        }

        return $links;
    }

    /**
     * The agent folder item of a default's seed (seedFiles), with the Project's instructions. Their bodies cannot be read inside a
     * database transaction (docs/reference/development-containers.md#agent-instructions). Instructions that cannot be read give no
     * item: the default keeps the folder its last seed placed, and its clones inherit that.
     *
     * @return list<array{folder: array{path: string, files: list<array{path: string, content: string}>}}>
     */
    public function seedAgentFolder(Project $project): array
    {
        try {
            $instructions = app(InstanceAgentInstructions::class);
            $agentFolder = $instructions->intent($project, $instructions->read($project));
        } catch (ResourceOperationException) {
            return [];
        }

        return [['folder' => ['path' => $agentFolder['folder'], 'files' => $agentFolder['files']]]];
    }

    /**
     * The root-owned drop-ins of T3's unit in a container with a T3: no default dependencies, and the runtime's recorded server
     * (docs/reference/development-containers.md#container-server). A clone's create writes them before its first start; the Node
     * converge rewrites each one whose text changed in every existing container (docs/reference/development-containers.md#existing-containers).
     *
     * @return list<array{path: string, content: string, mode: string}>
     */
    public static function t3DropIns(InstanceRuntime $runtime, InstanceFolders $folders): array
    {
        return [
            ['path' => self::T3BootDropIn, 'mode' => '0644',
                'content' => "# Managed by Orbit.\n[Unit]\nDefaultDependencies=no\nAfter=nftables.service local-fs.target systemd-journald.socket systemd-sysctl.service\nConflicts=shutdown.target\nBefore=shutdown.target\n"],
            ['path' => self::ServerDropIn, 'mode' => '0644', 'content' => $runtime->server()->dropIn($folders)],
        ];
    }

    /**
     * What the task copy's T3 offers, from the `settings.json` Orbit wrote at the copy's create (kept in its `instance.create` input).
     * When `providerInstances` is recorded, each provider keeps only the efforts whose provider instance is present in it. A legacy
     * copy whose create input holds no settings keeps Claude and Codex without Antigravity.
     *
     * @return array<string, list<string>>
     */
    public static function offered(InstanceRuntime $runtime): array
    {
        $input = Operation::query()->where('kind', 'instance.create')->where('target_type', 'instance')->where('target_id', $runtime->instance_id)
            ->orderBy('id')->value('input');
        $files = is_array($input) ? Arr::get($input, 'direct_provisioning.container.clone.files') : null;
        $settings = collect(is_array($files) ? $files : [])->first(static fn (mixed $file): bool => is_array($file) && ($file['path'] ?? null) === self::T3Settings);
        $instances = is_array($settings) ? Arr::get($settings, 'json.providerInstances') : null;
        if (! is_array($instances)) {
            return array_diff_key(self::copyProviders(), ['antigravity' => true]);
        }
        $offered = [];
        foreach (self::copyProviders() as $provider => $efforts) {
            $present = array_values(array_filter($efforts, static function (string $effort) use ($instances, $provider): bool {
                $instance = $instances[self::providerInstance($provider, $effort)] ?? null;

                return is_array($instance) && ($instance['enabled'] ?? true) !== false;
            }));
            if ($present !== []) {
                $offered[$provider] = $present;
            }
        }

        return $offered;
    }

    /**
     * Reads the target copy's model manifest once and returns both its listed slugs/aliases and its alias-to-canonical-slug map.
     *
     * @return array{models: array<string, list<string>>|null, aliases: array<string, array<string, string>>}
     */
    public static function copyCatalog(InstanceRuntime $runtime): array
    {
        $providers = self::manifestProviders($runtime);
        if (! is_array($providers)) {
            return ['models' => null, 'aliases' => []];
        }
        $drivers = ['claude' => 'claudeAgent', 'codex' => 'codex', 'antigravity' => 'antigravity'];
        $offered = [];
        $aliases = [];
        foreach ($drivers as $provider => $driver) {
            $models = Arr::get($providers, $driver.'.models');
            if (! is_array($models)) {
                continue;
            }
            $slugs = [];
            foreach ($models as $entry) {
                if (! is_array($entry)) {
                    continue;
                }
                $slug = is_string($entry['slug'] ?? null) && $entry['slug'] !== '' ? $entry['slug'] : null;
                if ($slug !== null) {
                    $slugs[] = $slug;
                }
                if (is_array($entry['aliases'] ?? null)) {
                    foreach ($entry['aliases'] as $alias) {
                        if (is_string($alias) && $alias !== '') {
                            $slugs[] = $alias;
                            if ($slug !== null) {
                                $aliases[$provider][$alias] = $slug;
                            }
                        }
                    }
                }
            }
            $slugs = array_values(array_unique($slugs));
            if ($slugs !== []) {
                $offered[$provider] = $slugs;
            }
        }

        return ['models' => $offered === [] ? null : $offered, 'aliases' => $aliases];
    }

    /**
     * The model slugs the task copy's recorded `/home/agent/.t3/userdata/model-manifest.json` lists per provider, when present in
     * its `instance.create` input; null when the copy has no recorded manifest.
     *
     * @return array<string, list<string>>|null
     */
    public static function offeredModels(InstanceRuntime $runtime): ?array
    {
        return self::copyCatalog($runtime)['models'];
    }

    /**
     * Alias-to-canonical-slug map from the task copy's `/home/agent/.t3/userdata/model-manifest.json`, keyed by provider.
     *
     * @return array<string, array<string, string>>
     */
    public static function offeredModelAliases(InstanceRuntime $runtime): array
    {
        return self::copyCatalog($runtime)['aliases'];
    }

    /**
     * @return array<array-key, mixed>|null
     */
    private static function manifestProviders(InstanceRuntime $runtime): ?array
    {
        $input = Operation::query()->where('kind', 'instance.create')->where('target_type', 'instance')->where('target_id', $runtime->instance_id)
            ->orderBy('id')->value('input');
        $files = is_array($input) ? Arr::get($input, 'direct_provisioning.container.clone.files') : null;
        $manifest = collect(is_array($files) ? $files : [])->first(
            static fn (mixed $file): bool => is_array($file) && ($file['path'] ?? null) === '/home/agent/.t3/userdata/model-manifest.json'
        );
        $providers = is_array($manifest) ? Arr::get($manifest, 'json.manifest.providers') : null;
        if (is_array($providers)) {
            return $providers;
        }
        $ssh = self::liveSshExecutor(app(SshExecutor::class));
        if ($ssh === null) {
            return null;
        }
        $node = $runtime->node;
        if (! is_string($node->wireguard_ip) || $node->wireguard_ip === '' || $runtime->container_name === '') {
            return null;
        }
        $project = $runtime->incus_project !== '' ? $runtime->incus_project : InstanceHostIntent::Project;
        try {
            $result = $ssh->execute(new SshConnection(
                host: $node->wireguard_ip,
                user: $node->user,
                port: 22,
                identityFile: app(SshKeyProvider::class)->privateKeyPath(),
                knownHostsFile: app(KnownHostsStore::class)->path(),
                connectTimeout: 2,
                commandTimeout: 5,
                shareConnection: false,
            ), new RemoteCommand(
                ['timeout', '4', 'sudo', '-n', 'incus', 'exec', '--project', $project, $runtime->container_name, '--', '/usr/bin/cat', '/home/agent/.t3/userdata/model-manifest.json'],
                maxOutputBytes: 262144,
                timeout: 5,
            ));
        } catch (Throwable) {
            return null;
        }
        if (! $result->succeeded() || $result->truncated) {
            return null;
        }
        $decoded = json_decode($result->stdout, true);
        $live = is_array($decoded) ? Arr::get($decoded, 'manifest.providers') : null;

        return is_array($live) ? $live : null;
    }

    /** Avoids spawning real SSH against unroutable test fixtures unless a test binds a fake SshExecutor. */
    private static function liveSshExecutor(SshExecutor $ssh): ?SshExecutor
    {
        return app()->runningUnitTests() && $ssh instanceof NativeSshExecutor ? null : $ssh;
    }

    /**
     * The T3 provider instance of a provider and effort in a task copy: `claudeMedium` for `claude` at `medium`, and the one
     * self::AntigravityInstance for `antigravity`.
     */
    public static function providerInstance(string $provider, string $effort): string
    {
        return $provider === 'antigravity' ? self::AntigravityInstance : $provider.ucfirst($effort);
    }

    /** The provider of a task copy's T3 provider instance (self::providerInstance), or null for an instance no provider has. */
    public static function instanceProvider(?string $instance): ?string
    {
        foreach (self::copyProviders() as $provider => $efforts) {
            foreach ($efforts as $effort) {
                if ($instance === self::providerInstance($provider, $effort)) {
                    return $provider;
                }
            }
        }

        return null;
    }

    /**
     * The model options a new thread of the provider and effort starts with. T3 0.1.7 sends Codex the effort of the thread's
     * `reasoningEffort` option on every turn and none otherwise, whatever Codex's own configuration says, so a Codex thread carries it.
     * A Claude instance sets `CLAUDE_CODE_EFFORT_LEVEL`. Conn takes Antigravity's thought_level in an options object.
     *
     * @return array{thought_level: string}|list<array{id: string, value: string}>
     */
    public static function providerOptions(string $provider, string $effort): array
    {
        return match ($provider) {
            'antigravity' => ['thought_level' => $effort],
            'codex' => [['id' => 'reasoningEffort', 'value' => $effort]],
            default => [],
        };
    }

    /**
     * The image's files that every container needs (InstanceImage::shared) and an empty linker cache. The stock `ldconfig.service`
     * runs at boot when the cache is empty, so the copy's first start builds a cache that knows the runtime folder's `lib`; the
     * dynamic linker ignores an empty cache until then (docs/reference/development-containers.md#existing-containers). Last, the
     * Node's Orbit root CA: the clone script reads it on the Node and adds its hashed name (docs/reference/development-containers.md#trust).
     * And `agent`'s NSS store, which names the trust module for Chromium: the clone script makes it or appends the entry
     * (InstanceImage::browserTrust). And the browser settings (self::browserEnvironment) for units and login shells: only a
     * new clone gets it, so a running container whose agent installed browsers into its own cache keeps finding them.
     *
     * @return list<array<string, int|string|list<string>>>
     */
    private static function bootFiles(InstanceFolders $folders): array
    {
        $browser = implode(' ', self::assignments(self::browserEnvironment($folders)));

        return [
            // The GitHub token's refresher program would push the largest intent past one command argument; a copy takes it from its seed,
            // which the image or the Node converge gave it, and an older seed has the units start nothing until its retake.
            ...array_map(static fn (array $file): array => ['path' => $file['path'], 'content' => $file['content'], 'uid' => $file['uid'],
                'gid' => $file['gid'], 'mode' => $file['mode']], array_filter(InstanceImage::shared(), static fn (array $file): bool => $file['path'] !== InstanceImage::GitHubToken)),
            ['path' => '/etc/ld.so.cache', 'content' => '', 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['source' => InstanceHostIntent::TrustSource, 'path' => InstanceHostIntent::TrustFile, 'hash_directory' => InstanceHostIntent::TrustDirectory,
                'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            InstanceImage::browserTrust(),
            ['path' => self::BrowserUnitFile, 'content' => "# Managed by Orbit.\n[Manager]\nDefaultEnvironment={$browser}\n", 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
            ['path' => self::BrowserShellFile, 'content' => "# Managed by Orbit.\nexport {$browser}\n", 'uid' => 0, 'gid' => 0, 'mode' => '0644'],
        ];
    }

    /**
     * T3's published port: WireGuard peers reach it through the proxy device.
     *
     * @return list<array<string, string>>
     */
    private function t3Firewall(Instance $instance, InstanceRuntime $runtime): array
    {
        $rule = ['route' => 'yes', 'interface_in' => self::WireGuardInterface, 'interface_out' => InstanceHostIntent::Network,
            'to_ip' => $runtime->bridge_address, 'to_port' => (string) InstanceHostIntent::T3Port, 'proto' => 'tcp'];

        return [
            [...$rule, 'rule' => 'allow', 'from_ip' => 'any', 'comment' => self::firewallPrefix($instance).'t3'],
        ];
    }

    /** Attached targets and the Node's development SMTP publication share one endpoint policy.
     * @param  array{host:string,port:int,docker:bool}|null  $mail
     * @param  list<array{id:int,process_id:int,process_name:string,host:string,port:int,docker:bool,host_env_key:string,port_env_key:string}>|null  $nodeServices
     * @return list<array{host:string,port:int,docker:bool,node_service?:bool,name?:string,description?:string,rule?:array<string,string>}>
     */
    private function targetAccesses(Instance $instance, InstanceRuntime $runtime, ?DatabaseConnection $primary, ?array $mail, ?array $nodeServices = null): array
    {
        $targets = $this->databaseAccesses($instance, $runtime, $primary);
        $attached = [];
        foreach ($nodeServices ?? InstanceNodeServiceTargets::endpoints($instance) as $endpoint) {
            $attached[$endpoint['host'].':'.$endpoint['port']] = ['host' => $endpoint['host'], 'port' => $endpoint['port'],
                'docker' => $endpoint['docker'], 'node_service' => true,
                ...($endpoint['docker'] ? [] : ['rule' => $this->tcpRule($instance, $runtime, $endpoint['host'], $endpoint['port'], false,
                    'node-service-'.$endpoint['host'].'-'.$endpoint['port'])])];
        }
        $targets = [...$targets, ...array_values($attached)];
        $websocket = $this->websocketAccess($instance, $runtime);
        if ($websocket !== null && ! isset($attached[$websocket['host'].':'.$websocket['port']])) {
            $targets[] = $websocket;
        }
        if ($mail !== null && ! in_array($mail, array_map(static fn (array $target): array => array_intersect_key($target, $mail), $targets), true)) {
            $targets[] = $mail;
        }

        return [...$targets, ...$this->ownSiteAccesses($instance, $runtime)];
    }

    /**
     * A clone's own site on the Instance bridge's gateway address (docs/reference/development-containers.md#the-own-site-from-inside):
     * one target on 443 per private Route name of the clone, by the same rule as its Caddy own sites. Its name gives the hosts line and
     * the NO_PROXY entry, and its rule the NIC ACL row, so nothing else lists the names.
     *
     * @return list<array{host: string, port: int, docker: false, name: string, description: string}>
     */
    private function ownSiteAccesses(Instance $instance, InstanceRuntime $runtime): array
    {
        $gateway = self::runsT3($runtime) ? InstanceHostIntent::gateway(Node::query()->findOrFail($runtime->node_id)) : null;
        if ($gateway === null) {
            return [];
        }
        $targets = [];
        foreach ($instance->routes()->orderBy('routes.id')->get() as $route) {
            if ($this->servesDevPorts($instance, $runtime, $route)) {
                $targets[$route->domain] = ['host' => $gateway, 'port' => 443, 'docker' => false, 'name' => $route->domain,
                    'description' => InstanceOwnSite::SiteDescription];
            }
        }

        return array_values($targets);
    }

    /**
     * The own-site targets of an access plan.
     *
     * @param  list<array<string, mixed>>  $access
     * @return list<array<string, mixed>>
     */
    private static function ownSite(array $access): array
    {
        return array_values(array_filter($access, static fn (array $target): bool => ($target['description'] ?? null) === InstanceOwnSite::SiteDescription));
    }

    /**
     * The bridge endpoints of an access plan: every target but a clone's own site, which the Node's own-site rows admit at the bridge
     * (InstanceOwnSite::bridgeAcl).
     *
     * @param  list<array<string, mixed>>  $access
     * @return list<array{host: string, port: int, docker: bool}>
     */
    private static function bridgeEndpoints(array $access): array
    {
        return array_values(array_map(static fn (array $target): array => ['host' => ValidatedData::string($target['host']),
            'port' => ValidatedData::integer($target['port']), 'docker' => (bool) $target['docker']],
            array_filter($access, static fn (array $target): bool => self::ownSite([$target]) === [])));
    }

    /**
     * The network paths of the Instance's attached database connections only, as `intent()` writes them: each server's ACL egress
     * rule, bridge endpoint and UFW rule. `env:sync` on a running container adds these and removes nothing.
     *
     * @return array{egress: list<array<string, string>>, bridge_endpoints: list<array{host: string, port: int, docker: bool}>, firewall: list<array<string, string>>}
     */
    public function connectionPaths(Instance $instance, InstanceRuntime $runtime): array
    {
        $access = $this->databaseAccesses($instance, $runtime, null);
        $websocket = $this->websocketAccess($instance, $runtime);

        return ['egress' => array_map(self::egressRule(...), $access),
            'bridge_endpoints' => array_map(static fn (array $target): array => ['host' => $target['host'], 'port' => $target['port'], 'docker' => $target['docker']], $access),
            'firewall' => array_column($access, 'rule'),
            // The websocket path is reconciled, not only added: a removed app closes it in the running container.
            'websocket' => $websocket === null ? null : ['egress' => [...self::egressRule($websocket), 'description' => self::WebSocketEgressDescription],
                'bridge_endpoint' => ['host' => $websocket['host'], 'port' => $websocket['port'], 'docker' => false], 'firewall' => $websocket['rule']],
            'websocket_comment' => self::firewallPrefix($instance).'websocket',
            // The egress rules that env:sync reconciles by description: the websocket app's, and a clone's own site with its development
            // ports. A rule of a description the plan no longer holds goes.
            'reconciled' => ['descriptions' => [self::WebSocketEgressDescription, InstanceOwnSite::SiteDescription, InstanceOwnSite::DevDescription],
                'egress' => $this->reconciledEgress($instance, $runtime, $websocket)],
            'private_names' => $this->privateNamesOf($instance, $runtime)];
    }

    /**
     * @param  array{host: string, port: int}|null  $websocket
     * @return list<array<string, string>>
     */
    private function reconciledEgress(Instance $instance, InstanceRuntime $runtime, ?array $websocket): array
    {
        $own = $this->ownSiteAccesses($instance, $runtime);
        $rules = $websocket === null ? [] : [[...self::egressRule($websocket), 'description' => self::WebSocketEgressDescription]];
        foreach ($own as $target) {
            $rules[] = [...self::egressRule($target), 'description' => $target['description']];
        }

        return $own === [] ? $rules : [...$rules, InstanceOwnSite::nicEgress(Node::query()->findOrFail($runtime->node_id))];
    }

    /**
     * The plan's private names of a container Instance, for each caller of the one NO_PROXY composer outside `intent()`.
     *
     * @return list<array{name: string, host: string, port: int}>
     */
    public function privateNamesOf(Instance $instance, InstanceRuntime $runtime): array
    {
        $websocket = $this->websocketAccess($instance, $runtime);

        return self::privateNames([...($websocket === null ? [] : [$websocket]), ...$this->ownSiteAccesses($instance, $runtime)])['private_names'] ?? [];
    }

    /**
     * The exact path to the private endpoint of the Instance's websocket app, or null without one (InstanceWebSocketTarget).
     *
     * @return array{host: string, port: int, docker: false, name: string, description: string, rule: array<string, string>}|null
     */
    private function websocketAccess(Instance $instance, InstanceRuntime $runtime): ?array
    {
        $endpoint = InstanceWebSocketTarget::endpoint($instance);

        return $endpoint === null ? null : ['host' => $endpoint['host'], 'port' => $endpoint['port'], 'docker' => false, 'name' => $endpoint['name'],
            'description' => self::WebSocketEgressDescription,
            'rule' => $this->tcpRule($instance, $runtime, $endpoint['host'], $endpoint['port'], false, 'websocket')];
    }

    /**
     * The fleet private names of the plan's targets, each with the exact address and port the plan admits for it. The container has no
     * DNS server, so Orbit writes each name into the container's hosts file, and the migrate's env check admits each name at that port.
     * Absent when no target has a name, so the plan of every other Instance stays as it was.
     *
     * @param  list<array<string, mixed>>  $access
     * @return array{}|array{private_names: list<array{name: string, host: string, port: int}>}
     */
    public static function privateNames(array $access): array
    {
        $names = array_values(array_map(static fn (array $target): array => ['name' => ValidatedData::string($target['name']),
            'host' => ValidatedData::string($target['host']), 'port' => ValidatedData::integer($target['port'])],
            array_filter($access, static fn (array $target): bool => isset($target['name']))));

        return $names === [] ? [] : ['private_names' => $names];
    }

    /**
     * The ACL egress rule that lets the container reach one TCP target.
     *
     * @param  array{host: string, port: int}  $target
     * @return array<string, string>
     */
    private static function egressRule(array $target): array
    {
        return ['action' => 'allow', 'destination' => $target['host'].'/32', 'protocol' => 'tcp',
            'destination_port' => (string) $target['port'], 'state' => 'enabled'];
    }

    /**
     * All attached server targets, regardless of driver or prefix. The primary create database may not have its target yet.
     * SQLite stays in the workspace. A repeated attachment of the same endpoint needs only one network path.
     *
     * @return list<array{host: string, port: int, docker: bool, rule: array<string, string>}>
     */
    private function databaseAccesses(Instance $instance, InstanceRuntime $runtime, ?DatabaseConnection $primary): array
    {
        $connections = $primary === null ? [] : [$primary->id => $primary];
        foreach (DatabaseConnectionTarget::query()->with('databaseConnection.server')->where('instance_id', $instance->id)
            ->orderByRaw("prefix = 'DB' desc")->orderBy('id')->get() as $target) {
            $connection = $target->databaseConnection;
            if ($connection->driver !== DatabaseDriver::Sqlite) {
                $connections[$connection->id] = $connection;
            }
        }
        $paths = [];
        foreach ($connections as $connection) {
            $access = $this->databaseAccess($instance, $runtime, $connection, $paths === [] ? 'database' : 'database-'.$connection->id);
            $paths[$access['host'].':'.$access['port']] ??= $access;
        }

        return array_values($paths);
    }

    /** The Node's target union, using the same endpoint source as each container's NIC policy.
     *
     * @return list<array{host: string, port: int, docker: bool}>
     */
    public function nodeEndpoints(Node $node): array
    {
        $endpoints = [];
        foreach (InstanceRuntime::query()->where('node_id', $node->id)->with('instance')->orderBy('id')->get() as $runtime) {
            foreach (self::bridgeEndpoints($this->targetAccesses($runtime->instance, $runtime, null, app(DevelopmentMail::class)->forInstance($runtime->instance),
                InstanceNodeServiceTargets::endpoints($runtime->instance, requireRunning: false))) as $endpoint) {
                $endpoints[$endpoint['host'].':'.$endpoint['port']] = $endpoint;
            }
        }
        ksort($endpoints);

        return array_values($endpoints);
    }

    /**
     * The way to the Instance's database server: the server's address and port. A server on the Instance's own Node is reached on the
     * Node; one on another Node through the Node's WireGuard address, as the bridge's NAT sends it.
     *
     * `$name` ends the rule's comment, so an Instance with more than one server keeps a rule for each.
     *
     * @return array{host: string, port: int, docker: bool, rule: array<string, string>}
     */
    private function databaseAccess(Instance $instance, InstanceRuntime $runtime, DatabaseConnection $database, string $name = 'database'): array
    {
        $host = $database->host;
        $port = $database->port;
        if (! is_string($host) || filter_var($host, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false || ! is_int($port)) {
            throw new ResourceOperationException('instance.database_clone_unsupported', 'A container reaches only a database server with an IPv4 address and a port.', 422);
        }
        $local = $database->server?->node_id === $runtime->node_id;

        return ['host' => $host, 'port' => $port, 'docker' => $local && $database->server->process?->runtime === ProcessRuntime::Docker,
            'rule' => $this->tcpRule($instance, $runtime, $host, $port, $local, $name)];
    }

    /** The exact TCP path shared by attached databases and remote Node services.
     * @return array<string,string>
     */
    public function tcpRule(Instance $instance, InstanceRuntime $runtime, string $host, int $port, bool $local, string $name): array
    {
        return ['rule' => 'allow', 'interface_in' => InstanceHostIntent::Network, 'from_ip' => $runtime->bridge_address,
            'to_ip' => $host, 'to_port' => (string) $port, 'proto' => 'tcp', 'comment' => self::firewallPrefix($instance).$name,
            ...($local ? [] : ['route' => 'yes', 'interface_out' => self::WireGuardInterface])];
    }

    /**
     * Whether an agent's development servers answer through the Instance's Route (docs/reference/development-containers.md#agent-development-servers):
     * an Instance that runs T3, with its own private Route. The default runs no agent. A public Route never serves them: the servers run as
     * `agent`, and the split of the two users keeps a public URL away from `agent`'s files. `$route` is the Route a caller renders;
     * without it, the Instance's own Route.
     */
    public function servesDevPorts(Instance $instance, InstanceRuntime $runtime, ?Route $route = null): bool
    {
        $route ??= $instance->routes()->whereNull('web_root')->orderBy('routes.id')->first();

        return self::runsT3($runtime) && $route instanceof Route && $route->publication !== RoutePublication::Public;
    }

    /** Every container but the Project's default runs T3 and has development ports: a clone, and a checkout that moved into a container. */
    public static function runsT3(InstanceRuntime $runtime): bool
    {
        return $runtime->t3_port !== null;
    }

    /** Every UFW rule of a container Instance carries this comment prefix. */
    public static function firewallPrefix(Instance $instance): string
    {
        return 'orbit:instance-'.$instance->id.'-';
    }

    /**
     * FrankenPHP, in classic mode, as `orbit` from the runtime folder, for a web-serving Project with a PHP version.
     * The port of the container's dev-server preset, `vp-dev` or `vite`, also directs PHP's development SSR requests to its own Vite server.
     *
     * @return list<array{name: string, content: string}>
     */
    public function units(Instance $instance, InstanceRuntime $runtime, string $application, ?int $devServerPort): array
    {
        $project = $instance->project;
        $version = $project->php_version;
        if ($this->webConfig($instance, $runtime) === null) {
            return [];
        }
        $path = self::path($project);
        $php = InstanceHostIntent::RuntimeFolder.'/current/php/'.$version.'/bin';
        $config = self::FrankenPhpConfig;
        $user = InstanceHostIntent::AppUser;
        $home = InstanceHostIntent::AppHome;
        $hotUrl = $devServerPort !== null && $instance->placementEnvironment() === 'development'
            ? "\nEnvironment=INERTIA_SSR_HOT_URL=http://127.0.0.1:{$devServerPort}" : '';

        return [['name' => self::FrankenPhpUnit, 'content' => <<<UNIT
            # Managed by Orbit.
            [Unit]
            Description=FrankenPHP
            After=network.target

            [Service]
            Type=simple
            User={$user}
            Group={$user}
            UMask=0007
            WorkingDirectory={$application}
            Environment=HOME={$home}
            Environment=PATH={$path}{$hotUrl}
            ExecStart={$php}/frankenphp run --config {$config} --adapter caddyfile
            Restart=always
            RestartSec=2

            [Install]
            WantedBy=multi-user.target

            UNIT]];
    }

    /**
     * One server configuration for create, clone, deploy and migrate. FrankenPHP's native CGI variables describe the plain upstream
     * connection, even with trusted_proxies; translate only HTTPS requests from the Node, leaving every other request untouched.
     *
     * @return array{path: string, content: string}|null
     */
    public function webConfig(Instance $instance, InstanceRuntime $runtime): ?array
    {
        $project = $instance->project;
        if (! $project->type->isWebServing() || ! is_string($project->php_version)) {
            return null;
        }
        $gateway = Ipv4Subnet::from(ValidatedData::string(Node::query()->whereKey($runtime->node_id)->value('instance_bridge')))->usableRange()[0];
        $template = file_get_contents(resource_path('instances/frankenphp.Caddyfile'));
        if (! is_string($template)) {
            throw new RuntimeException('The Instance FrankenPHP configuration is missing.');
        }
        $root = InstanceHostIntent::Workspace.'/'.trim($instance->root ?? $project->root ?? 'public', '/');

        return ['path' => self::FrankenPhpConfig, 'content' => strtr($template, [
            '__ORBIT_PROXY__' => $gateway, '__ORBIT_PORT__' => (string) self::WebPort,
            '__ORBIT_ROOT__' => addcslashes($root, '\\"'),
        ])];
    }

    /** The runtime folder's programs, behind the static PHP build of the Project's version. */
    public static function path(Project $project): string
    {
        $php = is_string($project->php_version) ? InstanceHostIntent::RuntimeFolder.'/current/php/'.$project->php_version.'/bin:' : '';

        return $php.InstanceHostIntent::RuntimeFolder.'/current/bin:/usr/local/bin:/usr/bin:/bin';
    }

    /**
     * @param  array<string, string>  $environment
     * @return list<string>
     */
    private static function assignments(array $environment): array
    {
        return array_map(static fn (string $name, string $value): string => "{$name}={$value}", array_keys($environment), $environment);
    }

    /** The recipe's shared folders; a Project update checks its container server against them too. */
    public function folders(): InstanceFolders
    {
        return $this->recipes->currentRecipe()->instances
            ?? throw new ResourceOperationException('instance.host_unavailable', 'The recipe holds no shared Instance folders.', 409);
    }
}
