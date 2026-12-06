<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Support\ValidatedData;

/**
 * The Rust receipt plan of `node.role_remove` (docs/reference/node-provisioning.md#remove-a-role): typed executor orders
 * built from `NativeNodeRoleRemovalInput::capture`, in the order of the Swamp workflow it replaces. Removal names only
 * what Orbit made: the captured units, Orbit-named files and folders, containers and Incus objects by name, catalogue
 * firewall rules by their exact form, and this role's publication entries. Admission reads what an order must guard
 * against: the live publication digests, the folder identities, the container IDs and the loaded units.
 */
final readonly class RustNodeRoleRemoval implements NodeRoleRemovalPlanner
{
    public const string Kind = 'node.role_remove';

    private const int UnitBudgetMs = 30_000;

    /** @var array<string,list<string>> The features one order kind needs, by action. */
    private const array Features = [
        'docker.container.read' => ['docker.container.read_presence'],
        'docker.volume.ensure' => ['docker.volume.ensure_unlabelled'],
        'resolved.link.ensure' => ['resolved.link.ensure_revert'],
        'systemd.unit.read' => ['systemd.unit.read_runtime'],
        'ufw.ensure_rule' => ['ufw.ensure_rule_tuple'],
    ];

    public function __construct(private RustReceiptPlan $worker) {}

    /**
     * The ordered steps across the Nodes the capture names, or a refusal before anything is recorded. `$offline` skips
     * every order for the departing Node (a node.remove child whose Node is gone); the other Nodes still withdraw. `$confirm`
     * false leaves out the one firewall read an otherwise empty plan sends: node.remove composes the plan with its own steps.
     *
     * @param  array<string,mixed>  $intent  NativeNodeRoleRemovalInput::capture
     * @return array{steps: array<string,array<string,mixed>>, participants: list<int>}
     *
     * @throws ResourceOperationException node.executor_unavailable, node_role.ci_busy
     */
    public function plan(Node $node, array $intent, bool $purge, bool $offline = false, bool $confirm = true): array
    {
        $role = RoleName::from(ValidatedData::string($intent['role']));
        $departing = $node->id;
        $steps = [];
        $participants = [];
        $add = function (string $name, int $on, string $action, array $input, ?array $expect = null) use (&$steps, &$participants, $departing, $offline): void {
            if ($offline && $on === $departing) {
                return;
            }
            $participants[] = $on;
            $steps[$name] = ['node' => $on, 'action' => $action, 'input' => $input, ...($expect === null ? [] : ['expect' => $expect])];
        };

        // The CI drain: the departing CI runner holds no guest in its project. A missing project is drained.
        if (! $offline && $role === RoleName::CiRunner && RouteExecutionProof::objects($intent['ci_host']) !== []) {
            $project = $this->read($departing, ['project' => ['incus.project.read', ['name' => 'orbit-ci', 'timeout_ms' => 5_000]]])['project'];
            $guests = array_filter(ValidatedData::stringList($project['used_by'] ?? []), static fn (string $use): bool => str_starts_with($use, '/1.0/instances/'));
            if (($project['state'] ?? null) === 'present' && $guests !== []) {
                throw new ResourceOperationException('node_role.ci_busy', 'The CI runner still runs guests. Remove the role once its CI work has drained.', 409);
            }
        }

        foreach (RouteExecutionProof::objects($intent['public_ssh']) as $index => $row) {
            $add("keep-public-ssh-{$index}", $this->nodeOf($row), 'ufw.ensure_rule', [...ValidatedData::object($row['rule']), 'ensure' => 'present']);
        }

        foreach (RouteExecutionProof::objects($intent['publications']) as $publication) {
            // An offline departing Node's own publication goes with the Node: nothing reaches it.
            if ($offline && ValidatedData::integer($publication['node_id']) === $departing) {
                continue;
            }
            $this->publication($publication, $add);
        }

        foreach (RouteExecutionProof::objects($intent['native']) as $index => $row) {
            if ($row['kind'] === 'listener') {
                $add("retire-seed-listener-{$index}", $this->nodeOf($row), 'incus.listener.ensure',
                    ['state' => 'absent', 'address' => ValidatedData::string($row['address']), 'trust_name' => ValidatedData::string($row['trust_name']), 'timeout_ms' => 10_000]);
            }
        }

        $units = [];
        foreach ([...RouteExecutionProof::objects($intent['stop_units']), ...RouteExecutionProof::objects($intent['remove_units'])] as $row) {
            $units[$this->nodeOf($row).':'.ValidatedData::string(ValidatedData::object($row['input'])['unit'])] = [$this->nodeOf($row), ValidatedData::string(ValidatedData::object($row['input'])['unit'])];
        }
        foreach (array_values($units) as $index => [$on, $unit]) {
            if ($offline && $on === $departing) {
                continue;
            }
            $read = $this->read($on, ['unit' => ['systemd.unit.read', ['unit' => $unit, 'budget_ms' => self::UnitBudgetMs, 'runtime' => true]]])['unit'];
            if (($read['load_state'] ?? null) !== 'not-found') {
                $add("stop-unit-{$index}", $on, 'systemd.unit.ensure', ['unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => self::UnitBudgetMs]);
            }
        }

        foreach (RouteExecutionProof::objects($intent['remove_containers']) as $index => $row) {
            $on = $this->nodeOf($row);
            if ($offline && $on === $departing) {
                continue;
            }
            $name = ValidatedData::string(ValidatedData::object($row['input'])['name']);
            // A presence read answers `null` for a missing container: nothing to remove.
            $found = $this->read($on, ['container' => ['docker.container.read', ['name' => $name, 'presence' => true, 'timeout_seconds' => 5]]], ['container'])['container'];
            if (is_string($found['id'] ?? null)) {
                $add("remove-container-{$index}", $on, 'docker.container.ensure',
                    ['name' => $name, 'state' => 'absent', 'expected_id' => $found['id'], 'force' => true, 'timeout_seconds' => 30]);
            }
        }

        $paths = [];
        foreach ([...RouteExecutionProof::objects($intent['files']), ...RouteExecutionProof::objects($intent['directories']), ...RouteExecutionProof::objects($intent['certificates'])] as $row) {
            $paths[] = [$this->nodeOf($row), ValidatedData::string($row['path'])];
        }
        foreach (RouteExecutionProof::objects($intent['native']) as $row) {
            if ($row['kind'] === 'directory') {
                $paths[] = [$this->nodeOf($row), ValidatedData::string($row['path'])];
            }
        }
        foreach ($paths as $index => [$on, $path]) {
            if ($offline && $on === $departing) {
                continue;
            }
            $this->removePath("remove-path-{$index}", $on, $path, $add);
        }

        foreach (RouteExecutionProof::objects($intent['reload_units']) as $row) {
            $on = $this->nodeOf($row);
            $add("reload-units-{$on}", $on, 'systemd.manager.ensure', ['reloaded' => true, 'budget_ms' => self::UnitBudgetMs]);
        }

        foreach (RouteExecutionProof::objects($intent['firewall']) as $index => $row) {
            $add("withdraw-rule-{$index}", $this->nodeOf($row), 'ufw.ensure_rule', [...ValidatedData::object($row['rule']), 'ensure' => 'absent']);
        }

        foreach (RouteExecutionProof::objects($intent['native']) as $index => $row) {
            $on = $this->nodeOf($row);
            match ($row['kind']) {
                'volume' => $purge ? $add("purge-volume-{$index}", $on, 'docker.volume.ensure', ['name' => ValidatedData::string($row['name']), 'state' => 'absent',
                    'labels' => ValidatedData::stringMap($row['labels']), 'unlabelled' => true, 'timeout_seconds' => 60]) : null,
                'incus' => $purge ? $add("purge-incus-{$index}", $on, match ($row['type']) {
                    'project' => 'incus.project.ensure', 'network' => 'incus.network.ensure', default => 'incus.acl.ensure',
                }, ['name' => ValidatedData::string($row['name']), 'state' => 'absent', 'timeout_ms' => 30_000,
                    ...($row['type'] === 'project' ? [] : ['project' => 'default'])]) : null,
                'resolved_revert' => $add("revert-dns-link-{$index}", $on, 'resolved.link.ensure',
                    ['link' => ValidatedData::string($row['link']), 'state' => 'reverted', 'unless_path' => ValidatedData::string($row['unless_path'])]),
                default => null,
            };
        }

        if ($steps === [] && $confirm) {
            // Nothing on any Node: the role's host work is already gone. One read every managed Linux Node answers (`firewall`)
            // confirms the Node, so a record-only role needs no role family.
            $steps['confirm-node'] = ['node' => $departing, 'action' => 'ufw.rule.list', 'input' => ['comment_prefix' => 'orbit-role-remove']];
        }
        $participants = array_values(array_unique([$departing, ...$participants]));
        foreach ($participants as $on) {
            $used = array_values(array_unique(array_column(array_filter($steps, static fn (array $step): bool => $step['node'] === $on), 'action')));
            $features = array_values(array_unique(array_merge([], ...array_map(static fn (string $action): array => self::Features[$action] ?? [], $used))));
            if ($used !== [] && ! $this->worker->available(self::Kind, $on, $used, $features, owned: true)) {
                throw self::unavailable();
            }
        }

        return ['steps' => $steps, 'participants' => $participants];
    }

    /** Whether the engine runs role removal at all, before any Node is read. */
    public function engineAvailable(): bool
    {
        return app(RustEngineWorker::class)->supportsLocalPlan(self::Kind.'.r1');
    }

    /**
     * One publisher's Caddyfile, shared pools and DNS files, each written unless the Node already holds the bytes it should
     * hold after the removal, and guarded by the digest it holds now. The Node, not the recorded prior publication, decides:
     * after a failed removal the record already leaves the role out, while the Node may still serve it. A pool whose version
     * leaves is removed and its service restarted.
     *
     * @param  array<string,mixed>  $publication
     * @param  callable(string,int,string,array<string,mixed>,array<string,mixed>|null=):void  $add
     */
    private function publication(array $publication, callable $add): void
    {
        $on = ValidatedData::integer($publication['node_id']);
        $before = ValidatedData::object($publication['before']);
        $after = ValidatedData::object($publication['after']);

        $caddy = is_array($after['caddy'] ?? null) ? ValidatedData::object($after['caddy']) : null;
        if ($caddy !== null) {
            $content = ValidatedData::string($caddy['content']);
            $live = self::digest($this->read($on, ['caddy' => ['file.read', ['path' => RouteHostSteps::Caddyfile]]])['caddy']);
            if ($live !== hash('sha256', $content)) {
                $add("publish-caddy-{$on}", $on, 'config.apply', RouteHostSteps::caddy($content, $live));
            }
        }

        $php = is_array($after['php'] ?? null) ? ValidatedData::object($after['php']) : null;
        $priorPhp = is_array($before['php'] ?? null) ? ValidatedData::object($before['php']) : null;
        $want = ValidatedData::stringMap((array) ($php['configurations'] ?? []));
        $had = ValidatedData::stringMap((array) ($priorPhp['configurations'] ?? []));
        if ($want !== []) {
            $user = ValidatedData::string($php['account_user'] ?? $priorPhp['account_user'] ?? '');
            $account = $this->read($on, ['account' => ['account.read', ['user' => $user]]])['account'];
            if (($account['state'] ?? null) !== 'present') {
                throw self::unavailable();
            }
            $group = ValidatedData::string($account['group']);
            $home = ValidatedData::string($account['home']);
            foreach ($want as $version => $content) {
                $live = self::digest($this->read($on, ['pool' => ['file.read', ['path' => self::pool($version)]]])['pool']);
                if ($live === hash('sha256', RouteHostSteps::render($content, $group, $home))) {
                    continue;
                }
                $pools = RouteHostSteps::pools([['version' => $version, 'user' => null, 'content' => ['blob' => ['content' => $content]]]], $group, $home,
                    static fn (): ?string => $live);
                $add("publish-pool-{$on}-{$version}", $on, 'config.apply', RouteHostSteps::apply(RouteHostSteps::CaddyLock, 'pool-'.$version,
                    $pools['files'], $pools['validators'], array_map(static fn (string $unit): array => ['unit' => $unit, 'load' => 'reload'], $pools['units'])));
            }
        }
        foreach (array_keys(array_diff_key($had, $want)) as $version) {
            if (($this->read($on, ['pool' => ['file.read', ['path' => self::pool((string) $version)]]])['pool']['state'] ?? null) === 'absent') {
                continue;
            }
            $add("remove-pool-{$on}-{$version}", $on, 'file.ensure', RouteHostSteps::absent(self::pool((string) $version)));
            $add("restart-pool-{$on}-{$version}", $on, 'systemd.unit.restart', ['unit' => "php{$version}-fpm.service", 'budget_ms' => self::UnitBudgetMs]);
        }

        $dns = is_array($after['dns'] ?? null) ? ValidatedData::object($after['dns']) : null;
        if ($dns !== null) {
            $records = ValidatedData::string($dns['records']);
            $catalog = ValidatedData::string($dns['catalog']);
            $live = $this->read($on, ['records' => ['file.read', ['path' => RouteHostSteps::Records]], 'catalog' => ['file.read', ['path' => RouteHostSteps::Catalog]]]);
            $liveRecords = self::digest($live['records']);
            $liveCatalog = self::digest($live['catalog']);
            if ($liveRecords !== hash('sha256', $records) || $liveCatalog !== hash('sha256', $catalog)) {
                $add("publish-dns-{$on}", $on, 'config.apply', RouteHostSteps::dns($records, $catalog, $liveRecords, $liveCatalog));
            }
        }
    }

    private static function pool(string $version): string
    {
        return "/etc/php/{$version}/fpm/pool.d/orbit-scopes.conf";
    }

    /**
     * Removes one Orbit-named path as its type asks: a file or a link with `file.ensure` absent, a folder by its device and
     * inode with `directory.discard`. A missing path adds nothing.
     *
     * @param  callable(string,int,string,array<string,mixed>,array<string,mixed>|null=):void  $add
     */
    private function removePath(string $name, int $on, string $path, callable $add): void
    {
        $found = $this->read($on, ['path' => ['file.read', ['path' => $path]]])['path'];
        if (($found['state'] ?? null) === 'absent') {
            return;
        }
        if (($found['type'] ?? null) !== 'directory') {
            $add($name, $on, 'file.ensure', RouteHostSteps::absent($path));

            return;
        }
        $identity = $this->read($on, ['folder' => ['directory.read', ['path' => $path]]])['folder'];
        if (($identity['state'] ?? null) !== 'present' || ! is_array($identity['identity'] ?? null)) {
            throw self::unavailable();
        }
        $add($name, $on, 'directory.discard', ['path' => $path, 'staging' => $path.'.orbit-role-remove', 'identity' => $identity['identity']]);
    }

    /**
     * One signed admission read on a Node, or the executor refusal when the Node cannot answer it.
     *
     * @param  array<string,array{0:string,1:array<string,mixed>}>  $requests
     * @param  list<string>  $absent  presence reads whose `null` answer means nothing is there
     * @return array<string,array<string,mixed>>
     */
    private function read(int $node, array $requests, array $absent = []): array
    {
        return $this->worker->read($node, $requests, hrtime(true) / 1e9 + 8, $absent) ?? throw self::unavailable();
    }

    /** @param array<string,mixed> $row */
    private function nodeOf(array $row): int
    {
        $host = ValidatedData::string(ValidatedData::object(ValidatedData::object($row['ssh'])['target'])['host']);

        return Node::query()->where('wireguard_ip', $host)->sole()->id;
    }

    /** @param array<string,mixed> $read */
    private static function digest(array $read): ?string
    {
        return ($read['state'] ?? null) === 'present' && is_string($read['sha256'] ?? null) ? $read['sha256'] : null;
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('node.executor_unavailable', 'The Node executors cannot remove this role. Run orbit node:converge <node> --base.', 409);
    }
}
