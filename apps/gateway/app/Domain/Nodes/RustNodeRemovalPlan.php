<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Fleet\RustPeerDnsAdmission;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Infrastructure\WireGuard\PeerDnsPolicy;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;

/**
 * node.remove on the Rust engine (docs/reference/node-provisioning.md#remove-a-node). Admission reads the Nodes the
 * removal touches and plans one ordered receipt plan:
 *
 * 1. the Metrics membership and each role's removal (RustNodeRoleRemoval);
 * 2. every step on the departing Node (public SSH, task host rules, the agent and its footprint, the management keys
 *    last, then the absent checks), while the bus still reaches it;
 * 3. the Hub cut, the point of no return: Orbit reaches the departing executor over the bus through the Hub;
 * 4. other-Node work only: the Router ingress rules, peer DNS, and the private DNS records.
 *
 * An offline removal plans no departing step. Each step answers on its own Node's executor; a Node that cannot answer
 * an admission read, or lacks an action or feature, refuses the removal with node.executor_unavailable.
 */
final readonly class RustNodeRemovalPlan
{
    public const string Kind = 'node.remove';

    private const int UnitBudgetMs = 30_000;

    private const string Interface = 'orbit';

    private const string HubUnit = 'wg-quick@orbit.service';

    private const string DnsListener = 'orbit-private-dns.socket';

    private const string PrometheusContainer = 'orbit-metrics-prometheus';

    /** The task host and container input rules a Node's removal withdraws, by their comment prefix. @var list<string> */
    private const array TaskRulePrefixes = ['orbit:task-vms-', 'orbit:task-containers-'];

    /** @var array<string,list<string>> The features one action needs, by action. */
    private const array Features = [
        'docker.container.read' => ['docker.container.read_presence'],
        'docker.volume.ensure' => ['docker.volume.ensure_unlabelled'],
        'file.ensure' => ['file.ensure.path_guard'],
        'resolved.link.ensure' => ['resolved.link.ensure_revert'],
        'ssh.authorized_key.ensure' => ['ssh.authorized_key.ensure_absent'],
        'systemd.unit.read' => ['systemd.unit.read_runtime', 'systemd.unit.read_template'],
        'ufw.ensure_rule' => ['ufw.ensure_rule_tuple'],
        'wireguard.dns_hook.ensure' => ['wireguard.dns_hook.insert'],
    ];

    public function __construct(private RustReceiptPlan $worker, private RustNodeRoleRemoval $roles, private RustPeerDnsAdmission $peerDns) {}

    /**
     * @param  array<string,mixed>  $intent  NodeRemovalInput::capture's intent
     * @return array{steps: array<string,array<string,mixed>>, participants: list<int>, unaddressable: list<string>, peer_dns_pending: list<int>}
     *
     * @throws ResourceOperationException node.executor_unavailable, node_role.ci_busy
     */
    public function plan(Node $node, array $intent, bool $offline): array
    {
        $steps = [];
        $unaddressable = [];
        $add = function (string $name, int $on, array $step) use (&$steps): void {
            $steps[$name] = ['node' => $on, ...$step];
        };

        $this->metrics($intent, $add);
        foreach (RouteExecutionProof::objects($intent['roles']) as $role) {
            $plan = $this->roles->plan($node, $role, false, $offline, confirm: false);
            foreach ($plan['steps'] as $name => $step) {
                $steps['role-'.ValidatedData::integer($role['assignment_id']).'-'.$name] = $step;
            }
        }
        if (! $offline && $node->platform === 'linux') {
            $unaddressable = $this->departing($node, $intent, $add);
        }
        $this->hub($node, $intent, $add);
        foreach (RouteExecutionProof::objects($intent['router_rules']) as $index => $row) {
            $add("withdraw-router-rule-{$index}", ValidatedData::integer($row['node_id']), [
                'action' => 'ufw.ensure_rule', 'input' => [...ValidatedData::object($row['rule']), 'ensure' => 'absent']]);
        }
        // A peer without an executor that refreshes its DNS keeps the departing Node's routing domain: harmless, since the
        // private DNS answers NXDOMAIN for the removed name. The result names it for `orbit fleet:peer-dns`.
        $pending = [];
        foreach (RouteExecutionProof::objects($intent['peers']) as $row) {
            $member = $this->nodeOf($row);
            $peer = Node::query()->findOrFail($member);
            try {
                $plan = $this->worker->available(self::Kind, $member, RustPeerDnsAdmission::Actions, RustPeerDnsAdmission::Features, owned: true)
                    ? $this->peerDns->plan($member, ['public_key' => $peer->wireguard_public_key, 'server' => $row['server'],
                        'domains' => $row['domains'], 'probe' => $row['probe']], self::Kind, owned: true)
                    : null;
            } catch (ResourceOperationException) {
                // The peer's live WireGuard state could not be verified for a refresh: it waits for `fleet:peer-dns`.
                $plan = null;
            }
            if ($plan === null) {
                $pending[] = $member;

                continue;
            }
            foreach ($plan as $name => $step) {
                $add("peer-dns-{$member}-{$name}", $member, $step);
            }
        }
        $hubId = $this->hubNode()?->id;
        foreach (RouteExecutionProof::objects($intent['dns']) as $row) {
            $on = ValidatedData::integer($row['node_id']);
            if ($on !== $hubId) {
                $this->dnsPublish("publish-dns-{$on}", $on, ValidatedData::object($row['after']), $add);
            }
        }

        $participants = array_values(array_unique(array_merge([$node->id], array_column($steps, 'node'))));
        foreach ($participants as $on) {
            if ($offline && $on === $node->id) {
                continue;
            }
            $used = array_values(array_unique(array_column(array_filter($steps, static fn (array $step): bool => $step['node'] === $on), 'action')));
            $features = array_values(array_unique(array_merge([], ...array_map(static fn (string $action): array => self::Features[$action] ?? [], $used))));
            if ($used !== [] && ! $this->worker->available(self::Kind, $on, $used, $features, owned: true)) {
                throw self::unavailable();
            }
        }

        return ['steps' => $steps, 'participants' => $participants, 'unaddressable' => $unaddressable, 'peer_dns_pending' => $pending];
    }

    /**
     * The departing Node's own steps, in order, before the Hub cut: public SSH stays reachable, the task host rules go, the
     * agent and its footprint stop and go, systemd reloads, the management keys go last, and the removed paths are checked.
     *
     * @param  array<string,mixed>  $intent
     * @param  callable(string,int,array<string,mixed>):void  $add
     * @return list<string> the comments of task host rules no order can address, kept on the Node
     */
    private function departing(Node $node, array $intent, callable $add): array
    {
        $on = $node->id;
        $publicSsh = ValidatedData::object($intent['public_ssh']);
        $add('keep-public-ssh', $on, ['action' => 'ufw.ensure_rule', 'input' => [...ValidatedData::object($publicSsh['rule']), 'ensure' => 'present']]);

        $unaddressable = [];
        $wanted = [...NodeFirewallRuleCatalog::TaskHostInputComments, ...NodeFirewallRuleCatalog::TaskContainerInputComments];
        foreach (self::TaskRulePrefixes as $prefix) {
            $listed = $this->read($on, ['rules' => ['ufw.rule.list', ['comment_prefix' => $prefix]]])['rules'];
            foreach (RouteExecutionProof::objects($listed['rules'] ?? []) as $index => $rule) {
                $comment = is_string($rule['comment'] ?? null) ? $rule['comment'] : '';
                if (! in_array($comment, $wanted, true)) {
                    continue;
                }
                if (($rule['unaddressable'] ?? false) === true) {
                    $unaddressable[] = $comment;

                    continue;
                }
                $add('withdraw-task-rule-'.substr(md5($prefix), 0, 6)."-{$index}", $on, ['action' => 'ufw.ensure_rule', 'input' => [...$rule, 'ensure' => 'absent']]);
            }
        }

        $footprints = ValidatedData::object($intent['footprints']);
        foreach (ValidatedData::stringList($footprints['units']) as $index => $unit) {
            // A service answers its runtime state; a timer has no main process, so its Orbit unit file says whether it is there.
            $present = str_ends_with($unit, '.service')
                ? ($this->read($on, ['unit' => ['systemd.unit.read', ['unit' => $unit, 'budget_ms' => self::UnitBudgetMs, 'runtime' => true]]])['unit']['load_state'] ?? null) !== 'not-found'
                : ($this->read($on, ['file' => ['file.read', ['path' => '/etc/systemd/system/'.$unit]]])['file']['state'] ?? null) !== 'absent';
            if ($present) {
                $add("stop-footprint-unit-{$index}", $on, ['action' => 'systemd.unit.ensure',
                    'input' => ['unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => self::UnitBudgetMs]]);
            }
        }
        $paths = [];
        foreach ([...RouteExecutionProof::objects($footprints['files']), ...RouteExecutionProof::objects($footprints['directories'])] as $row) {
            $paths[] = ValidatedData::string($row['path']);
        }
        foreach ($paths as $index => $path) {
            $this->removePath("remove-footprint-{$index}", $on, $path, $add);
        }
        $add('reload-departing-units', $on, ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'budget_ms' => self::UnitBudgetMs]]);

        // The keys go last of the departing steps. Orbit reaches the Node over the bus, never over SSH, so no later step
        // needs them; the control key, the last of the list, goes last.
        $user = $node->user ?? 'orbit';
        foreach (ValidatedData::stringList($intent['managed_keys']) as $index => $key) {
            $add("revoke-key-{$index}", $on, ['action' => 'ssh.authorized_key.ensure', 'input' => [
                'path' => "/home/{$user}/.ssh/authorized_keys", 'owner' => ['user' => $user, 'group' => $user, 'mode' => '0600'],
                'key' => $key, 'state' => 'absent',
            ]]);
        }
        foreach ($paths as $index => $path) {
            $add("check-footprint-{$index}", $on, ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => ['state' => 'absent']]);
        }

        return $unaddressable;
    }

    /**
     * The Hub cut: the departing peer leaves the Hub, planned from a live read. A present peer is removed and verified; an
     * absent one, which an earlier run removed, is verified only. The departing name's DNS expectation comes from the
     * admitted before and after records. The guarded writes take their input from the reads the engine records before them
     * (node_tool/remove.rs).
     *
     * @param  array<string,mixed>  $intent
     * @param  callable(string,int,array<string,mixed>):void  $add
     */
    private function hub(Node $node, array $intent, callable $add): void
    {
        $hubRows = RouteExecutionProof::objects($intent['hub']);
        $hub = $this->hubNode();
        if ($hubRows === [] || ! $hub instanceof Node) {
            return;
        }
        $row = $hubRows[0];
        $hubKey = $hub->wireguard_public_key;
        if (! is_string($hubKey) || ! is_string($hub->wireguard_ip)) {
            throw self::unavailable();
        }
        $config = ValidatedData::string($row['config']);
        $port = ValidatedData::integer($row['port']);
        $peerPath = NodeWireGuardHubInput::peerFile($node->id);
        $live = $this->read($hub->id, [
            'peers' => ['wireguard.peers.read', ['interface' => self::Interface]],
            'config' => ['file.read', ['path' => '/etc/wireguard/orbit.conf']],
            'peer' => ['file.read', ['path' => $peerPath]],
        ]);
        $peers = ValidatedData::object($live['peers']['peers'] ?? null);
        if (count($peers) > 128) {
            throw self::unavailable();
        }
        $departingKey = $node->wireguard_public_key;
        $present = is_string($departingKey) && array_key_exists($departingKey, $peers);
        $remaining = $peers;
        if (is_string($departingKey)) {
            unset($remaining[$departingKey]);
        }

        $read = static fn (string $action, array $input, array $expect): array => ['action' => $action, 'input' => $input, 'expect' => $expect, 'capture' => true];
        $write = static fn (string $action, array $input): array => ['action' => $action, 'input' => $input];
        $file = static fn (string $path): array => ['path' => $path];
        $revision = static fn (array $read): array => ['state' => 'present', 'type' => 'file', 'sha256' => $read['sha256'] ?? null,
            'uid' => $read['uid'] ?? null, 'gid' => $read['gid'] ?? null, 'mode' => $read['mode'] ?? null];
        $interface = ['interface' => self::Interface];
        $unit = ['unit' => self::HubUnit, 'budget_ms' => self::UnitBudgetMs, 'template' => true];
        $ready = ['active_state' => 'active', 'unit_file_state' => 'enabled'];
        $link = ['public_key' => $hubKey, 'up' => true, 'listen_port' => $port, 'fwmark' => $port];
        $on = $hub->id;

        $add('read-hub-unit', $on, $read('systemd.unit.read', $unit, $ready));
        $add('read-hub-key', $on, $read('wireguard.key.read', $file(NodeWireGuardHubInput::KeyFile), ['public_key' => $hubKey]));
        $add('read-hub-link', $on, $read('wireguard.link.read', $interface, $link));
        $dns = $this->hubDns($node, $intent, $hub);
        if ($dns !== null) {
            $add('read-neighbor-dns', $on, $read('dns.private.query', $dns['neighbor'], $dns['answer']));
            if ($dns['departing'] !== null) {
                $add('read-departing-dns', $on, $read('dns.private.query', $dns['departing'], $dns['answer']));
            }
        }
        if ($present) {
            $add('read-hub-peers', $on, $read('wireguard.peers.read', $interface, ['peers' => $peers]));
            if (($live['config']['state'] ?? null) !== 'present' || ($live['config']['sha256'] ?? null) !== hash('sha256', $config)) {
                $add('read-hub-config', $on, $read('file.read', $file('/etc/wireguard/orbit.conf'), $revision($live['config'])));
                $add('ensure-hub-config', $on, $write('file.ensure', RouteHostSteps::plain('/etc/wireguard/orbit.conf', $config, 'root', 'root', '0600')));
            }
            if (($live['peer']['state'] ?? null) === 'present') {
                $add('read-peer-file', $on, $read('file.read', $file($peerPath), $revision($live['peer'])));
                $add('remove-peer-file', $on, $write('file.ensure', $file($peerPath)));
            }
            $add('apply-hub-peers', $on, $write('wireguard.peers.ensure', ['departing_key' => $departingKey]));
        } elseif (($live['peer']['state'] ?? null) === 'present') {
            $add('read-peer-file', $on, $read('file.read', $file($peerPath), $revision($live['peer'])));
            $add('remove-peer-file', $on, $write('file.ensure', $file($peerPath)));
        }
        $add('verify-hub-unit', $on, $read('systemd.unit.read', $unit, $ready));
        $add('verify-hub-link', $on, $read('wireguard.link.read', $interface, $link));
        $add('verify-hub-peers', $on, $read('wireguard.peers.read', $interface, ['peers' => $remaining]));
        $add('verify-peer-file', $on, $read('file.read', $file($peerPath), ['state' => 'absent']));
        if ($dns !== null) {
            $after = $dns['after_records'];
            $add('publish-dns', $on, $write('config.apply', RouteHostSteps::dns($after['records'], $after['catalog'], $dns['live_records'], $dns['live_catalog'])));
            $add('enable-dns-listener', $on, $write('systemd.unit.ensure', RouteHostSteps::running(self::DnsListener)));
            $add('verify-dns-records', $on, $read('file.read', $file(RouteHostSteps::Records), ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $after['records'])]));
            $add('verify-dns-catalog', $on, $read('file.read', $file(RouteHostSteps::Catalog), ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $after['catalog'])]));
            $add('verify-dns-listener', $on, $read('systemd.unit.read', ['unit' => self::DnsListener, 'budget_ms' => self::UnitBudgetMs], ['active_state' => 'active']));
            $add('verify-neighbor-dns', $on, $read('dns.private.query', $dns['neighbor'], $dns['answer']));
            // The departing name is never queried after the publication. A withdrawn name gets no authoritative answer,
            // only an upstream NXDOMAIN or a failure, so the records and catalog digests above prove its withdrawal.
        }
    }

    /**
     * The Hub's DNS work, when the Hub publishes private DNS: the neighbour name that must keep answering, the departing
     * name while the Hub still serves it, and the live digests the publication is guarded by.
     *
     * @param  array<string,mixed>  $intent
     * @return array{neighbor: array<string,string>, departing: array<string,string>|null, answer: array<string,mixed>, after_records: array{records: string, catalog: string}, live_records: ?string, live_catalog: ?string}|null
     */
    private function hubDns(Node $node, array $intent, Node $hub): ?array
    {
        $row = array_find(RouteExecutionProof::objects($intent['dns']), static fn (array $row): bool => $row['node_id'] === $hub->id);
        if ($row === null) {
            return null;
        }
        $before = ValidatedData::object($row['before']);
        $after = ValidatedData::object($row['after']);
        $records = ValidatedData::string($after['records']);
        $neighbor = self::recordAddress(ValidatedData::string($before['records']), PeerDnsPolicy::PRIVATE_PROBE);
        if ($neighbor === null || ! is_string($node->wireguard_ip) || ! is_string($hub->wireguard_ip)) {
            throw self::unavailable();
        }
        $answer = ['rcode' => 'NOERROR', 'authoritative' => true, 'matches' => true];
        $tld = is_string($node->tld) && $node->tld !== '' ? $node->tld : null;
        if ($tld !== null && self::names($records, ValidatedData::string($after['catalog']), $tld) !== null) {
            // The admitted after records must no longer name the departing Node.
            throw self::unavailable();
        }
        // The departing name is read before the cut only while the Hub serves it now. The recorded state of a Node whose
        // earlier removal failed already leaves the name out, while the Hub still serves it until a publication lands. A
        // name it does not serve (never served, or withdrawn by an earlier run) gets no authoritative answer to expect.
        $window = ['offset' => 0, 'length' => 32_768];
        $live = $this->read($hub->id, ['records' => ['file.read', ['path' => RouteHostSteps::Records, 'content' => $window]],
            'catalog' => ['file.read', ['path' => RouteHostSteps::Catalog, 'content' => $window]]]);
        $digest = static fn (array $read): ?string => ($read['state'] ?? null) === 'present' && is_string($read['sha256'] ?? null) ? $read['sha256'] : null;
        $text = static function (array $read): ?string {
            $encoded = $read['content']['base64'] ?? null;
            $bytes = is_string($encoded) ? base64_decode($encoded, true) : false;

            return is_string($bytes) && strlen($bytes) === ($read['size'] ?? -1) ? $bytes : null;
        };
        $liveRecords = $text($live['records']) ?? '';
        $liveCatalog = $text($live['catalog']);
        $named = $tld !== null && $liveCatalog !== null && self::names($liveRecords, $liveCatalog, $tld) === $node->wireguard_ip;

        return [
            'neighbor' => ['server' => $hub->wireguard_ip, 'name' => PeerDnsPolicy::PRIVATE_PROBE, 'address' => $neighbor],
            'departing' => $named ? ['server' => $hub->wireguard_ip, 'name' => $tld, 'address' => $node->wireguard_ip] : null,
            'answer' => $answer,
            'after_records' => ['records' => $records, 'catalog' => ValidatedData::string($after['catalog'])],
            'live_records' => $digest($live['records']), 'live_catalog' => $digest($live['catalog']),
        ];
    }

    /**
     * The address the private DNS answers for `$name`: a `host-record` line of the records, or a record or suffix of the
     * catalog the private DNS listener serves.
     */
    private static function names(string $records, string $catalog, string $name): ?string
    {
        $listed = self::recordAddress($records, $name);
        if ($listed !== null) {
            return $listed;
        }
        $decoded = json_decode($catalog, true);
        foreach (['records', 'suffixes'] as $part) {
            $address = is_array($decoded) && is_array($decoded[$part] ?? null) ? ($decoded[$part][$name] ?? null) : null;
            if (is_string($address)) {
                return $address;
            }
        }

        return null;
    }

    /** The address of one `host-record=<name>,<address>` line, or null. */
    private static function recordAddress(string $records, string $name): ?string
    {
        foreach (explode("\n", $records) as $line) {
            if (str_starts_with($line, 'host-record='.$name.',')) {
                $address = substr($line, strlen('host-record='.$name.','));

                return filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false ? $address : null;
            }
        }

        return null;
    }

    /**
     * One other DNS Node's records and catalog, written unless the Node already holds them (the live-digest rule).
     *
     * @param  array<string,mixed>  $after
     * @param  callable(string,int,array<string,mixed>):void  $add
     */
    private function dnsPublish(string $name, int $on, array $after, callable $add): void
    {
        $records = ValidatedData::string($after['records']);
        $catalog = ValidatedData::string($after['catalog']);
        $live = $this->read($on, ['records' => ['file.read', ['path' => RouteHostSteps::Records]], 'catalog' => ['file.read', ['path' => RouteHostSteps::Catalog]]]);
        $digest = static fn (array $read): ?string => ($read['state'] ?? null) === 'present' && is_string($read['sha256'] ?? null) ? $read['sha256'] : null;
        if ($digest($live['records']) !== hash('sha256', $records) || $digest($live['catalog']) !== hash('sha256', $catalog)) {
            $add($name, $on, ['action' => 'config.apply', 'input' => RouteHostSteps::dns($records, $catalog, $digest($live['records']), $digest($live['catalog']))]);
        }
    }

    /**
     * The Metrics membership without the departing Node, written in place where it changed, then one Prometheus reload.
     *
     * @param  array<string,mixed>  $intent
     * @param  callable(string,int,array<string,mixed>):void  $add
     */
    private function metrics(array $intent, callable $add): void
    {
        $changed = null;
        foreach (RouteExecutionProof::objects($intent['metrics_files']) as $index => $row) {
            $on = $this->nodeOf($row);
            $input = ValidatedData::object($row['input']);
            $path = ValidatedData::string($input['path']);
            $content = ValidatedData::string($input['content']);
            $live = $this->read($on, ['file' => ['file.read', ['path' => $path]]])['file'];
            $sha = ($live['state'] ?? null) === 'present' && is_string($live['sha256'] ?? null) ? $live['sha256'] : null;
            if ($sha === hash('sha256', $content)) {
                continue;
            }
            if ($sha === null) {
                throw self::unavailable();
            }
            $add("metrics-membership-{$index}", $on, ['action' => 'file.overwrite_in_place',
                'input' => ['path' => $path, 'from_sha256' => $sha, 'content' => ['blob' => ['content' => $content]]]]);
            $changed = $on;
        }
        if ($changed !== null) {
            $add('metrics-reload', $changed, ['action' => 'docker.container.signal',
                'input' => ['name' => self::PrometheusContainer, 'signal' => 'HUP', 'timeout_seconds' => 20], 'receipt_expect' => ['signal' => 'HUP']]);
        }
    }

    /**
     * Removes one Orbit-owned path as its type asks: a file or a link with `file.ensure` absent, a folder by its device and
     * inode with `directory.discard`. A missing path adds nothing.
     *
     * @param  callable(string,int,array<string,mixed>):void  $add
     */
    private function removePath(string $name, int $on, string $path, callable $add): void
    {
        $found = $this->read($on, ['path' => ['file.read', ['path' => $path]]])['path'];
        if (($found['state'] ?? null) === 'absent') {
            return;
        }
        if (($found['type'] ?? null) !== 'directory') {
            $add($name, $on, ['action' => 'file.ensure', 'input' => RouteHostSteps::absent($path)]);

            return;
        }
        $identity = $this->read($on, ['folder' => ['directory.read', ['path' => $path]]])['folder'];
        if (($identity['state'] ?? null) !== 'present' || ! is_array($identity['identity'] ?? null)) {
            throw self::unavailable();
        }
        $add($name, $on, ['action' => 'directory.discard', 'input' => ['path' => $path, 'staging' => $path.'.orbit-node-remove', 'identity' => $identity['identity']]]);
    }

    /**
     * Whether the Node's executor answers one signed read now: the online removal's reachability check.
     */
    public function reachable(Node $node): bool
    {
        // `ufw.rule.list` is in the firewall family every managed Linux Node enables, so a missing family is not mistaken
        // for an unreachable Node.
        return $this->worker->read($node->id, ['probe' => ['ufw.rule.list', ['comment_prefix' => 'orbit:']]], hrtime(true) / 1e9 + 8) !== null;
    }

    /**
     * The step-name prefixes of the departing-Node categories an earlier run of this Node's removal finished whole: every
     * one of its steps on the departing Node done in that run. An offline result drops their artifacts from its retained
     * list; a category an earlier run left partly done stays listed.
     *
     * @param  list<string>  $categories  prefixes such as `role-12-`, `footprint`, `revoke-key-`
     * @return list<string>
     */
    public static function finishedEarlier(Node $node, array $categories): array
    {
        $finished = [];
        $operations = Operation::query()->where('kind', self::Kind)->where('target_type', 'node')->where('target_id', $node->id)->pluck('id');
        foreach ($operations as $operation) {
            $steps = OperationEngineStep::query()->where('operation_id', $operation)->where('node_id', $node->id)->get(['name', 'status']);
            foreach ($categories as $category) {
                $members = $steps->filter(static fn (OperationEngineStep $step): bool => self::inCategory((string) $step->name, $category));
                if ($members->isNotEmpty() && $members->every(static fn (OperationEngineStep $step): bool => $step->status === 'done')) {
                    $finished[] = $category;
                }
            }
        }

        return array_values(array_unique($finished));
    }

    private static function inCategory(string $name, string $category): bool
    {
        return $category === 'footprint'
            ? str_starts_with($name, 'stop-footprint-unit-') || str_starts_with($name, 'remove-footprint-') || $name === 'reload-departing-units'
            : str_starts_with($name, $category);
    }

    /** @param array<string,mixed> $row */
    private function nodeOf(array $row): int
    {
        $host = ValidatedData::string(ValidatedData::object(ValidatedData::object($row['ssh'])['target'])['host']);

        return Node::query()->where('wireguard_ip', $host)->sole()->id;
    }

    private function hubNode(): ?Node
    {
        return Node::query()->whereHas('roles', static fn ($q) => $q->where('role', RoleName::Vpn))->first();
    }

    /**
     * @param  array<string,array{0:string,1:array<string,mixed>}>  $requests
     * @return array<string,array<string,mixed>>
     */
    private function read(int $node, array $requests): array
    {
        return $this->worker->read($node, $requests, hrtime(true) / 1e9 + 8) ?? throw self::unavailable();
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('node.executor_unavailable', 'The Node executors cannot remove this Node. Run orbit node:converge <node> --base, or remove an unreachable Node with --offline --force.', 409);
    }
}
