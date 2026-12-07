<?php

declare(strict_types=1);

namespace App\Actions\Nodes;

use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\NodeDesiredConvergeInput;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RustNodeSshPlan;
use App\Domain\Nodes\SwampRoleUnits;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Admits node.base_inventory to the Rust engine (docs/reference/rollout-base-inventory.md). The profile follows the Node's
 * active roles, in this order: a database, websocket or analytics role makes it `services`, a router role `router`, a
 * swamp role `swamp`. `services` and `router` run on the executor; `swamp` retires with Swamp and answers
 * node.executor_unavailable.
 */
final readonly class AdmitNodeBaseInventoryAction
{
    /** @var list<array{0: string, 1: list<RoleName>}> */
    private const array Profiles = [
        ['services', [RoleName::Database, RoleName::WebSocket, RoleName::Analytics]],
        ['router', [RoleName::Router]],
        ['swamp', [RoleName::Swamp]],
    ];

    public function __construct(
        private OperationIdempotency $idempotency,
        private ManagedNodeEligibility $eligibility,
        private RustNodeSshPlan $rust,
    ) {}

    /** The profile of a Node's active roles in the documented order, or null when it has none of them. */
    public static function profile(Node $node): ?string
    {
        $roles = [];
        foreach ($node->roles()->where('status', LifecycleStatus::Active)->get() as $assignment) {
            $roles[] = $assignment->role;
        }
        foreach (self::Profiles as [$profile, $names]) {
            if (array_any($names, static fn (RoleName $name): bool => in_array($name, $roles, true))) {
                return $profile;
            }
        }

        return null;
    }

    public function execute(Node $node, string $requestId): Operation
    {
        $profile = self::profile($node);
        if ($profile === null || ! $this->eligibility->allows($node)) {
            throw new ResourceOperationException('node.base_inventory_unsupported', 'Base inventory is unavailable for this Node.', 422);
        }
        if (($replay = $this->idempotency->replay('node.base_inventory')) !== null) {
            return $replay;
        }

        $verifier = $node->agent_secret_hash;
        $pending = $node->agent_secret_pending_hash;
        if (! is_string($verifier) || preg_match('/\A[a-f0-9]{64}\z/D', $verifier) !== 1
            || ($pending !== null && preg_match('/\A[a-f0-9]{64}\z/D', $pending) !== 1)) {
            throw new ResourceOperationException('node.base_inventory_unavailable', 'Base inventory requires an agent verifier.', 503);
        }
        $port = $profile === 'services' ? config('orbit.websocket.port') : 0;
        if (! is_int($port) || $port < 0 || $port > 65535) {
            throw new ResourceOperationException('node.base_inventory_unavailable', 'The recorded WebSocket port is unavailable.', 503);
        }
        if (! $this->rust->inventoryAvailable($node->id, $profile)) {
            throw new ResourceOperationException('node.executor_unavailable',
                'The Node executor cannot read this base inventory profile. Run orbit node:converge <node> --base.', 409);
        }
        $bound = [
            'node_id' => $node->id, 'profile' => $profile, 'expected' => (object) $this->expectedDigests($node, $profile),
            'websocket_port' => $port, 'backing_containers' => $this->backingContainers($node),
        ];

        return DB::transaction(fn (): Operation => $this->rust->admitInventory($node,
            ['participant_node_ids' => [$node->id], 'profile' => $profile], $bound, $requestId, [$verifier, $pending]));
    }

    /** @return list<string> */
    private function backingContainers(Node $node): array
    {
        $ids = DatabaseServer::query()->where('node_id', $node->id)->where('status', LifecycleStatus::Active)
            ->whereNotNull('process_id')->pluck('process_id')->all();
        $analytics = NodeRole::query()->where('role', RoleName::Analytics)->where('status', LifecycleStatus::Active)->with('node')->first();
        if ($analytics !== null) {
            $settings = app(AnalyticsRoleSettingsRepository::class)->find($analytics->node);
            if ($settings !== null) {
                array_push($ids, $settings->postgresProcessId, $settings->clickhouseProcessId);
            }
        }
        $processes = $node->processes()->where('runtime', ProcessRuntime::Docker)->where(function ($query) use ($ids, $analytics, $node): void {
            $query->whereIn('id', $ids);
            if ($analytics?->node_id === $node->id) {
                $query->orWhere('name', PlausibleProcess::NAME);
            }
        })->orderBy('id')->get(['id', 'name']);
        $renderer = app(DockerProcessRenderer::class);

        return array_values($processes->map($renderer->containerName(...))->all());
    }

    /** @return array<string,string> */
    private function expectedDigests(Node $node, string $profile): array
    {
        $intent = app(NodeDesiredConvergeInput::class)->baseIntent($node);
        $agent = ValidatedData::object($intent['agent']);
        $expected = [
            '/usr/local/bin/orbit-agent' => ValidatedData::string($agent['sha256']),
            '/etc/orbit/agent/config.toml' => hash('sha256', ValidatedData::string($agent['configuration'])),
            '/etc/orbit/agent/ca.pem' => hash('sha256', ValidatedData::string($agent['certificate'])),
            '/etc/systemd/system/orbit-agent.service' => hash('sha256', ValidatedData::string($agent['unit'])),
        ];
        foreach (['kernel', 'updates'] as $part) {
            $policy = ValidatedData::object($intent[$part]);
            foreach (is_array($policy['files']) ? $policy['files'] : [] as $file) {
                $file = ValidatedData::stringMap($file);
                $expected[$file['path']] = hash('sha256', $file['content']);
            }
        }
        $roles = $intent['role_units'];
        foreach (is_array($roles) ? $roles : [] as $unit) {
            $unit = ValidatedData::stringMap($unit);
            $expected['/etc/systemd/system/'.$unit['name']] = hash('sha256', $unit['content']);
        }
        if ($profile === 'swamp') {
            $expected['/etc/systemd/system/orbit-swamp-serve.service'] = hash('sha256', SwampRoleUnits::for($node->user, $node->id)['serve']);
        }
        $executor = $intent['executor'] ?? null;
        if ($profile === 'services' && is_array($executor) && $executor['skip'] === null && $executor['plan_error'] === null) {
            $expected[ValidatedData::string($executor['path'])] = ValidatedData::string($executor['sha256']);
            foreach ([
                '/etc/orbit/executor/gateway.pub' => 'gateway_keys',
                '/etc/orbit/executor/node' => 'node',
                '/etc/orbit/executor/enabled' => 'enabled',
                '/etc/orbit/executor/restore-threads' => 'restore_threads',
                '/etc/systemd/system/orbit-executor.service' => 'unit',
                '/etc/sudoers.d/orbit-executor-relay' => 'sudoers',
            ] as $path => $key) {
                $expected[$path] = hash('sha256', ValidatedData::string($executor[$key]));
            }
        }

        return $expected;
    }
}
