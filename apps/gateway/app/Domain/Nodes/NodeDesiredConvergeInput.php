<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Data\Fleet\DesiredCliReleaseData;
use App\Domain\Fleet\CliConvergePlan;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Tools\ActiveToolPolicy;
use App\Domain\Tools\ToolConvergeIntent;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\MachineSoftware\MachineRecipe;
use App\Infrastructure\MachineSoftware\RecipeLoader;
use App\Infrastructure\MachineSoftware\VitePlusRuntimeLock;
use App\Infrastructure\Nodes\NodeAgentSshExecutor;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Throwable;

/** Immutable, recorded desired state. No live reads and no Instance publication payloads. */
final readonly class NodeDesiredConvergeInput
{
    /** The bound of the roles phase on a Node that runs the Instance host branch, in seconds. */
    public const int InstanceHostRolesSeconds = 1800;

    /** @param list<string> $roles
     * @return array{intent:array<string,mixed>,execution_secrets:array<string,mixed>}
     */
    public function capture(Node $node, array $roles, bool $all, Operation $operation, ?Node $hub, bool $release = false, ?DesiredCliReleaseData $cli = null, ActiveToolPolicy|Throwable|null $toolPolicy = null): array
    {
        // The agent's configuration refuses an unsupported Node before any execution copy.
        $agent = $this->agent($node);
        $recipe = new RecipeLoader()->source();
        // A rekey's pending key may already be on the Node: the agent phase accepts it beside the current key.
        $verifiers = implode(',', array_filter([(string) $node->agent_secret_hash, $node->agent_secret_pending_hash], is_string(...)));
        $copies = ['agent_verifier' => app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'node-converge-operation-'.$operation->id.'-agent-verifier', $verifiers)];
        $plans = [];
        $playbook = null;
        foreach ($node->roles()->whereIn('role', $roles)->orderBy('id')->get() as $assignment) {
            $snapshot = app(NodeRoleDirectInput::class)->captureForConverge($node, $assignment);
            $plan = app(NativeNodeRoleAddInput::class)->capture($node, $assignment, $snapshot, [], $operation, true, includePublications: false);
            $rolePlan = $plan['intent'];
            $runtime = ValidatedData::object($rolePlan['runtime']);
            $gatewayDns = $runtime['gateway_dns'];
            if (is_array($gatewayDns) && (isset($gatewayDns['listener']) || isset($gatewayDns['withdraw']))) {
                $playbook = 'operation-node-converge-local-dns.yml';
            }
            // A converge consumes only the target runtime, never role admission's publication/fleet plays.
            $rolePlan['publications'] = [];
            $rolePlan['exporters'] = [];
            $rolePlan['prometheus'] = null;
            $plans[] = [...$rolePlan, ...$this->roleResources($rolePlan, $recipe, $assignment->role)];
            if (array_intersect_key($copies, $plan['execution_secrets']) !== []) {
                throw new \LogicException('Converge role execution-copy names must be distinct.');
            }
            $copies = [...$copies, ...$plan['execution_secrets']];
        }

        return ['intent' => $this->intent($node, $agent, $roles, $all, $hub, $plans, $playbook, $release, $cli, $operation->id, $toolPolicy), 'execution_secrets' => $copies];
    }

    /**
     * The Node-local resources consumed by node-converge-role.yml and node-converge-role-check.yml.
     *
     * @param  array<string,mixed>  $rolePlan
     * @return array{directories:mixed,files:mixed,php:list<array<string,mixed>>,services:list<array<string,mixed>>}
     */
    public function roleResources(array $rolePlan, MachineRecipe $recipe, RoleName $role): array
    {
        $versions = array_keys($recipe->phpExtensions($recipe->profile($role->value)));
        $phpPlans = array_map(ValidatedData::object(...), is_array($rolePlan['php'] ?? null) ? $rolePlan['php'] : []);
        $services = array_map(ValidatedData::object(...), is_array($rolePlan['services'] ?? null) ? $rolePlan['services'] : []);

        return ['directories' => $rolePlan['directories'], 'files' => $rolePlan['files'],
            'php' => array_values(array_filter($phpPlans, static fn (array $php): bool => in_array($php['version'], $versions, true))),
            'services' => array_values(array_filter($services, static fn (array $service): bool => preg_match('/^php([0-9.]+)-fpm[.]service$/', ValidatedData::string($service['name']), $match) !== 1 || in_array($match[1], $versions, true)))];
    }

    /**
     * The intent of a base converge (`node.converge` with `base: true`), as {@see capture()} builds it, without an Operation:
     * it makes no execution copy and writes nothing. The nested-fleet refresh compares its digest (`orbit:node-converge-digest`).
     *
     * @return array<string,mixed>
     */
    public function baseIntent(Node $node, ?DesiredCliReleaseData $cli = null): array
    {
        return $this->intent($node, $this->agent($node), [], false, null, [], null, cli: $cli);
    }

    /** The digest of {@see baseIntent()}: it holds no time, token or random id, so it moves only when the base intent does. */
    public function baseDigest(Node $node): string
    {
        return hash('sha256', json_encode($this->baseIntent($node), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }

    /**
     * The SHA-256 of the Node's default converge intent, as its admission captures it, for a fixed Operation ID: the capture runs in a
     * transaction that rolls back, so it records nothing and pushes no execution copy (SwampDispatch drops the copies of a rolled back
     * transaction). The nested-fleet refresh compares it (`orbit:node-converge-digest`).
     */
    public function defaultDigest(Node $node): string
    {
        $operation = new Operation(['kind' => 'node.converge']);
        $operation->id = 0;
        DB::beginTransaction();
        try {
            // As StartNodeConvergeAction admits it: the role that runs the Instance container branch gets its bridge before the capture.
            $node = Node::query()->findOrFail($node->id);
            $selected = NodeConvergeScope::roles($node, false, null);
            app(InstanceHostIntent::class)->prepare($node, $selected);
            $intent = $this->capture($node, $selected, true, $operation, NodeNetworkReservation::hub())['intent'];
        } finally {
            DB::rollBack();
        }
        // Each capture mints a new certificate leaf version (NodeRoleCertificateInput) and stamps the Instance bridge with its admission
        // time (InstanceHostIntent): values of the Operation, not inputs, as the converge's own phase digests read them
        // (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change).
        if (is_array($intent['roles'] ?? null)) {
            $intent['roles'] = array_map(function (mixed $role): mixed {
                if (! is_array($role)) {
                    return $role;
                }
                $certificates = is_array($role['certificates'] ?? null) ? $role['certificates'] : [];
                if (is_array($certificates['leaves'] ?? null)) {
                    $certificates['leaves'] = array_map(fn (mixed $leaf): array => array_diff_key(ValidatedData::object($leaf), ['version' => true]), $certificates['leaves']);
                    $role['certificates'] = $certificates;
                }
                $runtime = is_array($role['runtime'] ?? null) ? $role['runtime'] : [];
                if (is_array($runtime['instances'] ?? null)) {
                    $runtime['instances'] = InstanceHostIntent::withoutAdmission(ValidatedData::object($runtime['instances']));
                    $role['runtime'] = $runtime;
                }

                return $role;
            }, $intent['roles']);
        }

        return hash('sha256', json_encode($intent, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }

    /** @return array<string,mixed> */
    private function agent(Node $node): array
    {
        $apps = ValidatedData::object($node->settings['apps'] ?? []);
        $root = ValidatedData::nullableString($apps['path'] ?? null) ?? ($node->user === 'root' ? '/root' : '/home/'.$node->user).'/apps';

        return app(NodeAgentSshExecutor::class)->configurationForRoot($node, $root);
    }

    /**
     * @param  array<string,mixed>  $agent
     * @param  list<string>  $roles
     * @param  list<array<string,mixed>>  $plans
     * @return array<string,mixed>
     */
    private function intent(Node $node, array $agent, array $roles, bool $all, ?Node $hub, array $plans, ?string $playbook, bool $release = false, ?DesiredCliReleaseData $cli = null, ?int $owner = null, ActiveToolPolicy|Throwable|null $toolPolicy = null): array
    {
        $delivery = app(AgentDelivery::class);
        $recipe = new RecipeLoader()->source();
        $tools = $all ? app(ToolConvergeIntent::class)->capture($node, $owner, activePolicy: $toolPolicy) : [];
        $network = null;
        if (($all || in_array('vpn', $roles, true) || in_array('router', $roles, true)) && $hub !== null && $node->wireguard_ip !== null) {
            $network = app(NodeNetworkConvergeInput::class)->converge($node);
            $network['hub'] = [...NodeWireGuardHubInput::intent($hub), 'public_key' => $hub->wireguard_public_key];
        }

        return ['node_id' => $node->id, 'user' => $node->user,
            'ssh' => app(SwampSshExecutionInput::class)->forNode($node), 'roles' => $plans, 'selected_roles' => $roles,
            'agent' => [...$agent, 'sha256' => $delivery->pin($node), 'url' => $delivery->artifacts()[AgentDelivery::key($node)]['url'] ?? null],
            'cli' => $release ? null : app(CliConvergePlan::class)->nodeInput($node, $cli), 'kernel' => NodeKernelPolicy::intent(), 'updates' => NodeUpdatePolicy::for($node), 'recipe' => $recipe->json,
            'vp_lock' => VitePlusRuntimeLock::read($recipe->tools['vp']->forArchitecture('amd64')),
            ...(GatewayReleaseHost::retiredFpm($node) ? ['retired_gateway_fpm' => true] : []),
            'tools' => $tools, 'repositories' => app(ToolConvergeIntent::class)->repositories($tools), 'network' => $network, 'role_units' => NodeRoleUnits::for($node),
            // Managed Linux Nodes carry the executor in the base converge (docs/reference/executor.md).
            ...(($executor = NodeExecutorInput::for($node)) === null ? [] : ['executor' => $executor]),
            ...($playbook === null ? [] : ['playbook' => $playbook]),
            // The roles phase that runs the Instance host branch (InstanceHostIntent::role) may rebuild the stock, Instance and nested images
            // and the runtime folder, as a changed image package list or recipe makes it (docs/reference/development-containers.md#the-roles-phase-bound);
            // every other converge keeps 900 s.
            ...(($hostRole = app(InstanceHostIntent::class)->role($node)) !== null && in_array($hostRole->value, $roles, true)
                ? ['roles_seconds' => self::InstanceHostRolesSeconds] : [])];
    }
}
