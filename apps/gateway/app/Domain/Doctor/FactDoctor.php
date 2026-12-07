<?php

declare(strict_types=1);

namespace App\Domain\Doctor;

use App\Actions\Doctor\Intent\RuntimeDoctorIntent;
use App\Data\Doctor\DoctorFamilyReportData;
use App\Data\Doctor\DoctorNodeReportData;
use App\Data\Doctor\DoctorReportData;
use App\Domain\Engine\MachineBus;
use App\Domain\Firewall\FirewallInspectionInput;
use App\Domain\Firewall\LiveFirewallSnapshot;
use App\Domain\Fleet\FleetReboot;
use App\Domain\Fleet\FleetRebootAlerts;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceRemovalReaper;
use App\Domain\Instances\InstanceRemovalStatus;
use App\Domain\NodeFacts\NodeAgentLiveness;
use App\Domain\NodeFacts\NodeAgentState;
use App\Domain\NodeFacts\NodeFactKind;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\NodeConvergeDeferral;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Nodes\NodeRoleServiceCatalog;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\Node;
use App\Models\NodeFact;
use App\Models\Operation;
use App\Models\ProcessArtifact;
use Carbon\CarbonImmutable;
use Illuminate\Support\Str;
use UnexpectedValueException;

/**
 * Doctor from the facts each Node's agent reported (`host`, `units`, `ufw`), its liveness and its executor's report on the
 * machine bus, compared with what the Gateway records. It starts no run and never reaches a Node. A check whose fact has not arrived is unverifiable,
 * never guessed. The families it does not check report nothing.
 */
final readonly class FactDoctor
{
    /** At least this much free space on `/`, and at least a tenth of it. */
    private const int MinimumFreeKib = 2_097_152;

    /**
     * How long a kept `/` reading counts: three host intervals of the agent (60 s each). A running agent reads `/`
     * within one interval, so a reading kept for longer is old, and the disk check is unverifiable.
     */
    public const int KeptRootSeconds = 180;

    /** Fewer free normal slots than this before a normal container splits a full-size gap warns. */
    private const int IdRangeSmallSlots = 4;

    public function __construct(
        private NodeAgentLiveness $liveness,
        private ManagedNodeEligibility $eligibility,
        private NodeRoleServiceCatalog $services,
        private RuntimeDoctorIntent $runtime,
        private FirewallInspectionInput $firewall,
        private MachineBus $bus,
        private ToolDoctor $tools,
    ) {}

    /**
     * @param  list<Node>  $nodes
     * @param  list<DoctorFamily>  $families  all families when empty
     */
    public function report(array $nodes, array $families): DoctorReportData
    {
        $selected = array_values(array_filter(DoctorFamily::cases(), static fn (DoctorFamily $family): bool => $families === [] || in_array($family, $families, true)));

        $instances = in_array(DoctorFamily::Instance, $selected, true) ? self::instancesWithRemovals($nodes) : [];
        $writeFences = $nodes !== [] && in_array(DoctorFamily::DatabaseServer, $selected, true) ? self::databaseWriteFences($nodes) : [];

        return DoctorReportData::fromNodes(array_map(fn (Node $node): DoctorNodeReportData => $this->node(
            $node, $selected, $instances[$node->id] ?? [], $writeFences[$node->id] ?? [],
        ), $nodes));
    }

    /**
     * @param  list<DoctorFamily>  $families
     * @param  list<array{0:Instance,1:?InstanceRemoval}>  $instances
     * @param  list<Operation>  $writeFences
     */
    private function node(Node $node, array $families, array $instances, array $writeFences): DoctorNodeReportData
    {
        $agent = $this->liveness->for($node);
        $facts = $agent === null ? [] : NodeFact::query()->where('node_id', $node->id)
            ->whereIn('kind', [NodeFactKind::Host, NodeFactKind::Units, NodeFactKind::Ufw, NodeFactKind::Firewall])->get()
            ->mapWithKeys(static fn (NodeFact $fact): array => [$fact->kind->value => $fact->data])->all();
        $managed = $this->eligibility->isManagedForObservation($node);
        $inspect = static fn (DoctorFamily $family): DoctorFamilyInspection => new DoctorFamilyInspection($family, $node, $agent, $facts, $managed);

        return DoctorNodeReportData::fromFamilies($node->id, $node->name, array_map(fn (DoctorFamily $family): DoctorFamilyReportData => match ($family) {
            DoctorFamily::Node => $this->nodeFamily($inspect($family)),
            DoctorFamily::Role => $this->roleFamily($inspect($family)),
            DoctorFamily::Process => $this->processFamily($inspect($family)),
            DoctorFamily::Firewall => $this->firewallFamily($inspect($family)),
            DoctorFamily::Instance => $this->instanceFamily($inspect($family), $instances),
            DoctorFamily::Tool => $this->tools->inspect($inspect($family)),
            DoctorFamily::DatabaseServer => $this->databaseServerFamily($inspect($family), $writeFences),
            default => DoctorFamilyReportData::fromIssues($family, 0, []),
        }, $families), $agent);
    }

    /**
     * @param  list<Node>  $nodes
     * @return array<int, list<Operation>>
     */
    private static function databaseWriteFences(array $nodes): array
    {
        $writes = Operation::query()->whereIn('node_id', array_map(static fn (Node $node): int => $node->id, $nodes))
            ->where('kind', 'database.write')->where('error_code', 'database.write_outcome_unknown')
            ->where(static fn ($query) => $query->where('state->engine->hold_resource', true)
                ->orWhereNotNull('state->engine->write_fence_released_at'))
            ->get(['id', 'node_id', 'lock_key', 'state']);
        $byNode = [];
        foreach ($writes as $write) {
            if ($write->node_id !== null) {
                $byNode[$write->node_id][] = $write;
            }
        }

        return $byNode;
    }

    /** @param list<Operation> $writes */
    private function databaseServerFamily(DoctorFamilyInspection $check, array $writes): DoctorFamilyReportData
    {
        $code = DatabaseServerDoctorIssueCode::WriteFenceHeld->value;
        foreach ($writes as $write) {
            $check->read($write->id, [$code], static function () use ($check, $code, $write): void {
                if ($write->lock_key !== null && data_get($write->state, 'engine.hold_resource') === true) {
                    $session = data_get($write->state, 'engine.write_session.id');
                    $server = data_get($write->state, 'engine.write_session.server.uuid');
                    $witness = is_int($session) && is_string($server) && Str::isUuid($server)
                        ? " MySQL connection {$session} on server {$server}." : '';
                    $check->issue($code, $write->id, "Operation {$write->id}",
                        'Orbit could not confirm the MySQL write session stopped. The database write fence is held.'.$witness,
                        'session stopped', 'unconfirmed');
                }
                $check->observed($write->id, $code);
            });
        }

        return $check->report();
    }

    private function nodeFamily(DoctorFamilyInspection $check): DoctorFamilyReportData
    {
        $node = $check->node;
        if (! $check->managed) {
            return $check->report();
        }
        if ($node->status !== LifecycleStatus::Active) {
            $check->issue('node.lifecycle_not_active', $node->id, $node->name, 'Node lifecycle is not active.', 'active', $node->status->value);
        }
        $check->observed($node->id, 'node.lifecycle_not_active');
        // The fleet reboot pass records when a Node became due; the Gateway reads it, not the Node (ADR 0253).
        $due = FleetReboot::dueSince($node->id);
        if ($due !== null && $due->lessThan(CarbonImmutable::now()->subDays(FleetRebootAlerts::OverdueDays))) {
            $check->issue('node.reboot_due', $node->id, $node->name, 'The Node has needed a reboot for more than '.FleetRebootAlerts::OverdueDays.' days.',
                'rebooted within '.FleetRebootAlerts::OverdueDays.' days', 'due since '.$due->toIso8601String());
        }
        $check->observed($node->id, 'node.reboot_due');
        $deferral = app(NodeConvergeDeferral::class);
        if ($deferral->expired($node)) {
            $names = implode(', ', $deferral->containers($node));
            $check->issue('node.converge_deferred', $node->id, $node->name, $deferral->finding($node),
                'restarted within one hour', $names !== '' ? $names : 'still deferred');
        }
        $check->observed($node->id, 'node.converge_deferred');
        $this->idRanges($check);
        // Signed orders expire seconds after the Gateway signs them, so a Node's clock must follow a time source. The Node's
        // executor reports it on the machine bus; a Node without a fresh executor report is not checked.
        $synchronized = $this->bus->nodeClock($node->id);
        if ($synchronized === false) {
            $check->issue('node.clock_unsynchronized', $node->id, $node->name, 'The Node\'s clock does not follow a time source.', 'synchronized', 'not synchronized');
        }
        if ($synchronized !== null) {
            $check->observed($node->id, 'node.clock_unsynchronized');
        }
        if ($check->agent === null) {
            return $check->report();
        }
        $check->read($node->id, ['node.platform_mismatch', 'node.architecture_mismatch', 'node.ssh_unreachable'], function () use ($check, $node): void {
            $host = $check->fact(NodeFactKind::Host);
            $os = is_string($host['os'] ?? null) ? $host['os'] : throw new UnexpectedValueException('host');
            $arch = is_string($host['arch'] ?? null) ? $host['arch'] : throw new UnexpectedValueException('host');
            if ($os !== $node->platform) {
                $check->issue('node.platform_mismatch', $node->id, $node->name, 'Node platform differs from intent.', $node->platform, $os);
            }
            if (self::architecture($arch) !== self::architecture((string) $node->architecture)) {
                $check->issue('node.architecture_mismatch', $node->id, $node->name, 'Node architecture differs from intent.', (string) $node->architecture, $arch);
            }
            $check->observed($node->id, 'node.platform_mismatch', 'node.architecture_mismatch', 'node.ssh_unreachable');
        });
        $check->read($node->id, ['node.disk_low'], function () use ($check, $node): void {
            $host = $check->fact(NodeFactKind::Host);
            $root = array_find(is_array($host['filesystems'] ?? null) ? $host['filesystems'] : [], static fn (mixed $fs): bool => is_array($fs) && ($fs['mount'] ?? null) === '/');
            $size = is_array($root) && is_int($root['size'] ?? null) ? intdiv($root['size'], 1024) : throw new UnexpectedValueException('disk');
            $free = is_int($root['free'] ?? null) ? intdiv($root['free'], 1024) : throw new UnexpectedValueException('disk');
            // A `/` reading kept from before the agent's first reading of `/` counts only for a short time.
            $kept = $root['kept_since'] ?? null;
            if ($kept !== null && (! is_string($kept) || CarbonImmutable::parse($kept)->addSeconds(self::KeptRootSeconds)->isBefore(CarbonImmutable::now()))) {
                throw new UnexpectedValueException('disk');
            }
            if ($size <= 0 || $free < 0 || $free > $size) {
                throw new UnexpectedValueException('disk');
            }
            if ($free < self::MinimumFreeKib || $free < $size / 10) {
                $check->issue('node.disk_low', $node->id, $node->name, 'The root filesystem has low free space.', 'at least 2 GiB and 10% free', "{$free} KiB free of {$size} KiB");
            }
            $check->observed($node->id, 'node.disk_low');
        });
        $check->read($node->id, ['node.instance_bridge_unhealthy'], function () use ($check, $node): void {
            $bridge = $check->fact(NodeFactKind::Host)['instance_bridge'] ?? null;
            if (is_array($bridge) && is_string($bridge['error_code'] ?? null)) {
                $check->issue('node.instance_bridge_unhealthy', $node->id, $node->name,
                    'Instance bridge endpoint refresh failed: '.$bridge['error_code'], 'healthy', $bridge['error_code']);
            }
            $check->observed($node->id, 'node.instance_bridge_unhealthy');
        });
        $agent = $check->agent;
        $check->read($node->id, ['node.agent_missing', 'node.agent_inactive', 'node.agent_view_stale'], function () use ($check, $node, $agent): void {
            match ($agent->state) {
                NodeAgentState::NotSeen => $check->issue('node.agent_missing', $node->id, $node->name, 'The Gateway never heard from the agent.', 'online', 'not seen'),
                NodeAgentState::Offline => $check->issue('node.agent_view_stale', $node->id, $node->name, 'The agent is silent.', 'online', 'silent since '.$agent->since),
                NodeAgentState::Unknown => throw new UnexpectedValueException('agent view'),
                default => null,
            };
            $check->observed($node->id, 'node.agent_missing', 'node.agent_inactive', 'node.agent_view_stale');
        });

        return $check->report();
    }

    /**
     * A warning from the last ID map read the Gateway kept (docs/reference/development-containers.md#the-doctor-warning). Only a Node
     * with a nested default of the full size needs a full-size range free for its seed and its copies; old copies retake no seed.
     */
    private function idRanges(DoctorFamilyInspection $check): void
    {
        $node = $check->node;
        $read = $node->id_ranges;
        // Only a Node with a kept read that shows few ranges asks for its runtimes, so most Nodes cost no query.
        if (is_array($read) && is_int($read['full'] ?? null) && is_int($read['small'] ?? null) && is_string($read['read_at'] ?? null)
            && ($read['full'] < 2 || $read['small'] < self::IdRangeSmallSlots)
            && Instance::query()->where('node_id', $node->id)->where('name', DefaultInstanceName::Name)
                ->whereHas('runtime', static fn ($runtime) => $runtime->where('incus_project', InstancePlacement::NestedProject)
                    ->where('idmap_size', InstanceHostIntent::TaskPlaceIds))->exists()) {
            $check->issue('node.id_ranges_low', $node->id, $node->name,
                'Few isolated ID ranges are free: a seed retake or copy of a full-size nested default may find none.',
                'at least 2 full-size ranges and '.self::IdRangeSmallSlots.' normal slots free',
                "{$read['full']} full-size, {$read['small']} normal slots free, read at {$read['read_at']}");
        }
        $check->observed($node->id, 'node.id_ranges_low');
    }

    private function roleFamily(DoctorFamilyInspection $check): DoctorFamilyReportData
    {
        $node = $check->node;
        if (! $check->managed) {
            return $check->report();
        }
        $roles = $node->roles()->orderBy('id')->get();
        foreach ($roles as $role) {
            if ($role->status !== LifecycleStatus::Active) {
                $check->issue('role.lifecycle_not_active', $role->id, $role->role->value, 'Role lifecycle is not active.', 'active', $role->status->value);
            }
            $check->observed($role->id, 'role.lifecycle_not_active');
        }
        if ($check->agent === null || $node->platform !== 'linux') {
            return $check->report();
        }
        foreach ($roles->where('status', LifecycleStatus::Active) as $role) {
            foreach ($this->services->forRole($role->role, $check->node) as $service) {
                $check->read($role->id, ['role.services_inactive'], function () use ($check, $role, $service): void {
                    $unit = $check->unit('systemd', $service.'.service') ?? throw new UnexpectedValueException('unit');
                    if ($unit['state'] !== 'active') {
                        $check->issue('role.services_inactive', $role->id, $role->role->value, 'A role service is not active.', 'active',
                            "{$service}.service: ".($unit['load'] ?? ($unit['state'] === 'not-found' ? 'not-found' : 'loaded')).'/'.$unit['state']);
                    }
                    $check->observed($role->id, 'role.services_inactive');
                });
            }
        }

        return $check->report();
    }

    private function processFamily(DoctorFamilyInspection $check): DoctorFamilyReportData
    {
        if (! $check->managed) {
            return $check->report();
        }
        $processes = $this->runtime->execute($check->node)['processes'];
        $this->processUpdates($check, $processes);
        if ($check->agent === null || $check->node->platform !== 'linux') {
            return $check->report();
        }
        foreach ($processes as $process) {
            $check->read($process['id'], ['process.runtime_missing', 'process.crash_loop', 'process.state_mismatch'], function () use ($check, $process): void {
                $units = $check->fact(NodeFactKind::Units);
                $systemd = $process['runtime'] === 'systemd';
                $name = $systemd ? substr($process['input']['name'], 0, -strlen('.service')) : $process['input']['name'];
                // Agents from 0.10.0 read every named Process unit and report the awake markers; an older report cannot
                // tell a missing unit from an unloaded one.
                $current = is_array($units['awake'] ?? null);
                if (! $systemd && ($units['docker'] ?? null) !== 'available') {
                    throw new UnexpectedValueException('docker');
                }
                $unit = $check->unit($process['runtime'], $name);
                if ($unit === null && $systemd && ! $current) {
                    throw new UnexpectedValueException('unit');
                }
                $state = $unit['state'] ?? 'missing';
                $missing = $unit === null || $state === 'not-found';
                $crash = $systemd && $process['desired'] === 'running' && $state === 'activating' && ($unit['sub'] ?? null) === 'auto-restart';
                if ($missing) {
                    $check->issue('process.runtime_missing', $process['id'], $process['name'], 'The managed Process runtime is missing.', 'present', 'absent');
                } elseif ($crash) {
                    $check->issue('process.crash_loop', $process['id'], $process['name'], 'The Process is restarting after failure.', 'running', 'activating/auto-restart');
                } else {
                    $stopped = $systemd ? $state === 'inactive' : in_array($state, ['created', 'exited'], true);
                    $healthy = $process['desired'] === 'stopped' ? $stopped : $state === ($systemd ? 'active' : 'running');
                    // A hibernating Process is stopped on purpose until its awake marker appears.
                    if (! $healthy && $stopped && $process['desired'] === 'running' && ! $process['keep_alive'] && $process['hibernation_path'] !== null) {
                        $healthy = $current ? ! in_array($process['hibernation_path'], (array) $units['awake'], true) : throw new UnexpectedValueException('awake marker');
                    }
                    if (! $healthy) {
                        $check->issue('process.state_mismatch', $process['id'], $process['name'], 'Process state differs from intent.', $process['desired'], $state);
                    }
                }
                $check->observed($process['id'], 'process.runtime_missing', 'process.crash_loop', 'process.state_mismatch');
            });
        }

        return $check->report();
    }

    /**
     * The daily release check's stored answer against the installed version; informational and without Node contact
     * (docs/reference/processes-and-schedules.md#upgrade-a-process).
     *
     * @param  list<array{id: int, name: string}>  $processes
     */
    private function processUpdates(DoctorFamilyInspection $check, array $processes): void
    {
        if ($processes === []) {
            return;
        }
        $names = array_column($processes, 'name', 'id');
        $artifacts = ProcessArtifact::query()->whereIn('process_id', array_keys($names))->get(['process_id', 'version', 'latest_version'])->keyBy('process_id');
        // Every Process is observed, so a finding retires once its artifact is gone or its version is unknown.
        foreach ($names as $id => $name) {
            $artifact = $artifacts->get($id);
            if ($artifact?->version !== null && $artifact->latest_version !== null && version_compare($artifact->latest_version, $artifact->version, '>')) {
                $check->issue('process.update_available', $id, $name, 'A newer upstream release of the Process is available.',
                    $artifact->latest_version, $artifact->version, DoctorIssueKind::Informational);
            }
            $check->observed($id, 'process.update_available');
        }
    }

    private function firewallFamily(DoctorFamilyInspection $check): DoctorFamilyReportData
    {
        $node = $check->node;
        if (! $check->managed) {
            return $check->report();
        }
        $rules = $node->firewallRules()->orderBy('id')->get();
        foreach ($rules as $rule) {
            if ($rule->status->value !== 'active') {
                $check->issue('firewall.lifecycle_not_active', $rule->id, $rule->identity(), 'Firewall rule lifecycle is not active.', 'active', $rule->status->value);
            }
            $check->observed($rule->id, 'firewall.lifecycle_not_active');
        }
        if ($check->agent === null || $node->platform !== 'linux') {
            return $check->report();
        }
        if ($node->firewall_backend === 'nft') {
            return $this->nftablesFirewall($check, $node);
        }
        $check->read("node:{$node->id}", ['firewall.backend_inactive'], function () use ($check, $node, $rules): void {
            $snapshot = LiveFirewallSnapshot::compare($check->fact(NodeFactKind::Ufw), $this->firewall->expected($node));
            // A row names its Orbit rule or operator rule; an Orbit-managed rule has no record, so it names the Node.
            $resource = static fn (string $name): int|string => $rules->first(static fn ($rule): bool => $rule->identity() === $name)->id ?? "node:{$node->id}";
            if ($snapshot['backend'] !== 'active') {
                $check->issue('firewall.backend_inactive', "node:{$node->id}", $node->name, 'UFW is inactive.', 'active', $snapshot['backend']);
            }
            foreach (array_filter($snapshot['live'], static fn (array $row): bool => $row['match'] === 'drift') as $row) {
                $check->issue('firewall.rule_mismatch', $resource($row['name']), $row['name'], 'Firewall rule differs from intent or has unsafe ordering.');
            }
            foreach ($snapshot['missing'] as $row) {
                $check->issue('firewall.rule_missing', $resource($row['name']), $row['name'], 'An intended firewall line is missing.', 'present', 'missing');
            }
            $check->observed("node:{$node->id}", 'firewall.backend_inactive');
            foreach ($rules as $rule) {
                $check->observed($rule->id, 'firewall.rule_mismatch', 'firewall.rule_missing');
            }
        });

        return $check->report();
    }

    /**
     * A Node on Orbit's nftables table (docs/reference/executor.md#the-nftables-policy), from the `firewall` fact: the live
     * table must carry the applied policy, no rollback or boot fallback may stand, and ufw's chains must be gone.
     */
    private function nftablesFirewall(DoctorFamilyInspection $check, Node $node): DoctorFamilyReportData
    {
        $codes = ['firewall.table_drift', 'firewall.policy_rolled_back', 'firewall.table_fallback', 'firewall.legacy_backend_active'];
        $check->read("node:{$node->id}", $codes, function () use ($check, $node, $codes): void {
            $fact = $check->fact(NodeFactKind::Firewall);
            $state = is_string($fact['state'] ?? null) ? $fact['state'] : 'absent';
            if (in_array($state, ['drift', 'absent'], true)) {
                $check->issue('firewall.table_drift', "node:{$node->id}", $node->name, "Orbit's nftables table does not carry the applied policy.", 'applied', $state);
            }
            if ($state === 'rolled_back') {
                $reason = is_array($fact['rolled_back'] ?? null) && is_string($fact['rolled_back']['reason'] ?? null) ? $fact['rolled_back']['reason'] : 'unknown';
                $check->issue('firewall.policy_rolled_back', "node:{$node->id}", $node->name, 'The executor restored the previous firewall policy.', 'applied', "rolled_back: {$reason}");
            }
            if ($state === 'fallback') {
                $check->issue('firewall.table_fallback', "node:{$node->id}", $node->name, 'The Node booted without its saved policy and runs the lockout floor alone.', 'applied', 'fallback');
            }
            if (($fact['ufw_loaded'] ?? false) === true) {
                $check->issue('firewall.legacy_backend_active', "node:{$node->id}", $node->name, "ufw's chains are loaded beside Orbit's nftables table.", 'absent', 'loaded');
            }
            $check->observed("node:{$node->id}", ...$codes);
        });

        return $check->report();
    }

    /**
     * A failed destroy that the removal reaper started again MaxRetries times and that failed again (InstanceRemovalReaper::stuck).
     * It reads the Gateway's own records, so it needs no fact. Every Instance of the Node is checked, so one whose removal was
     * restored resolves the Problem; the Instance's deletion resolves it as `resource_gone`. While a later retry runs, the
     * removal is `removing` again and the check gives no verdict, so the Problem neither resolves nor opens again each retry.
     */
    /** @param list<array{0:Instance,1:?InstanceRemoval}> $instances the Node's Instances with the removal each one requested */
    private function instanceFamily(DoctorFamilyInspection $check, array $instances): DoctorFamilyReportData
    {
        foreach ($instances as [$instance, $removal]) {
            if ($removal !== null && $removal->status === InstanceRemovalStatus::Removing && $removal->retry_count >= InstanceRemovalReaper::MaxRetries) {
                continue;
            }
            $refusal = $removal?->start_refusal === null ? '' : '; start refused: '.$removal->start_refusal;
            if ($removal !== null && InstanceRemovalReaper::stuck($removal)) {
                $step = $removal->failed_step->value ?? 'unknown';
                $check->issue(InstanceDoctorIssueCode::RemovalStuck->value, $instance->id, $instance->name,
                    sprintf('Removal %s failed at %s with %s after %d automatic retries%s.', $removal->id, $step, $removal->error_code ?? 'unknown',
                        $removal->retry_count, $refusal === '' ? '' : ", the last start refused with {$removal->start_refusal}"),
                    'removed', $step.': '.($removal->error_code ?? 'unknown').$refusal);
            } elseif ($removal !== null && $removal->status === InstanceRemovalStatus::Failed && $removal->start_refusal !== null) {
                // Before it is stuck, each refused reaper start shows at once with its own code (InstanceRemovalReaper::refused).
                $check->issue(InstanceDoctorIssueCode::RemovalRetryRefused->value, $instance->id, $instance->name,
                    sprintf('The removal reaper could not start removal %s again: %s. It tries again after its next delay.', $removal->id, $removal->start_refusal),
                    'admitted', $removal->start_refusal);
            }
            $check->observed($instance->id, InstanceDoctorIssueCode::RemovalStuck->value, InstanceDoctorIssueCode::RemovalRetryRefused->value);
        }

        return $check->report();
    }

    /**
     * Every Instance of the Nodes with the live removal it requested, in one query for the whole report, so the family costs the
     * same however many Nodes and Instances there are.
     *
     * @param  list<Node>  $nodes
     * @return array<int, list<array{0:Instance,1:?InstanceRemoval}>> by Node id
     */
    private static function instancesWithRemovals(array $nodes): array
    {
        $rows = Instance::query()->whereIn('instances.node_id', array_map(static fn (Node $node): int => $node->id, $nodes))
            ->leftJoin('instance_removal_members as removal_members', static fn ($join) => $join->on('removal_members.instance_id', '=', 'instances.id')
                ->whereNull('removal_members.row_deleted_at')->whereNull('removal_members.abandoned_at'))
            ->leftJoin('instance_removals as removals', static fn ($join) => $join->on('removals.id', '=', 'removal_members.instance_removal_id')
                ->on('removals.requested_instance_id', '=', 'instances.id'))
            ->orderBy('instances.id')
            ->get(['instances.id', 'instances.node_id', 'instances.name', 'removals.id as removal_id', 'removals.status as removal_status',
                'removals.kind as removal_kind', 'removals.retry_count as removal_retry_count', 'removals.error_code as removal_error_code',
                'removals.failed_step as removal_failed_step', 'removals.start_refusal as removal_start_refusal']);
        $grouped = [];
        foreach ($rows as $row) {
            $attributes = $row->getAttributes();
            $removal = $attributes['removal_id'] === null ? null : (new InstanceRemoval)->newFromBuilder(['id' => $attributes['removal_id'],
                'status' => $attributes['removal_status'], 'kind' => $attributes['removal_kind'], 'retry_count' => $attributes['removal_retry_count'],
                'error_code' => $attributes['removal_error_code'], 'failed_step' => $attributes['removal_failed_step'],
                'start_refusal' => $attributes['removal_start_refusal']]);
            $grouped[$row->node_id][] = [$row, $removal];
        }

        return $grouped;
    }

    private static function architecture(string $name): string
    {
        return ['amd64' => 'x86_64', 'aarch64' => 'arm64'][$name] ?? $name;
    }
}
