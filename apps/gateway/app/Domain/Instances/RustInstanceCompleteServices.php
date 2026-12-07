<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Instances\StartInstanceCompleteAction;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use InvalidArgumentException;
use RuntimeException;

/**
 * Captures the bounded Complete lane for a current app account and one ordinary Process.
 *
 * @phpstan-type Fields array<string, mixed>
 * @phpstan-type Observations array<string, Fields>
 * @phpstan-type Request array{string, Fields}
 * @phpstan-type Requests array<string, Request>
 * @phpstan-type Read \Closure(Requests): (Observations|null)
 */
final readonly class RustInstanceCompleteServices
{
    private const string Mark = '/var/lib/orbit/workspace-checkout';

    private const string PrivateStore = '/var/lib/orbit/vite-plus-home/js_runtime';

    private const string Runtime = '/opt/orbit-runtime/current';

    private const string UnitRoot = '/etc/systemd/system';

    private const string ProcessRoot = '/etc/orbit/processes';

    private const int InventoryLimit = 192;

    private const int ObservationSeconds = 15;

    private const int FreshnessSeconds = 2;

    public function __construct(private RustReceiptPlan $receipts) {}

    /** @param array<string, mixed> $result */
    public function observeCreate(Operation $create, string $run, array $result): ?PreparedCompleteServices
    {
        if (! in_array('instance.complete', config()->array('orbit.rust_receipt_plans'), true) || DB::transactionLevel() !== 0) {
            return null;
        }
        $caller = $create->triggered_by;
        if ($caller === null || ! self::admittedCaller($create, $caller)
            || $create->kind !== 'instance.create' || $create->target_type !== 'instance' || $create->operation_version !== 1
            || $create->status !== OperationStatus::Running || $create->cancel_requested_at !== null
            || $create->lock_key !== OperationStore::lockKey('instance', $create->target_id)
            || $run !== 'engine-'.$create->id || ($create->state['swamp_run_id'] ?? null) !== $run
            || ($result['instance_id'] ?? null) !== $create->target_id || ($result['ready'] ?? false) !== true
            || ($result['services'] ?? null) === 'seed' || ($result['fleet_start'] ?? null) === 'background'
            || isset($create->input['route_id'])
            || ($create->input['completion_deferred'] ?? false) === true) {
            return $this->refused('handover');
        }
        $instance = Instance::query()->with(['node', 'project', 'runtime'])->find($create->target_id);
        $runtime = $instance?->runtime;
        if ($instance === null || $runtime === null || ! $this->placement($instance, $runtime, $create)) {
            return $this->refused('placement');
        }
        try {
            $plan = StartInstanceCompleteAction::provisioning($instance, ValidatedData::object($create->input['direct_provisioning'] ?? []));
        } catch (ResourceOperationException) {
            return $this->refused('captured-services');
        }
        $deadline = hrtime(true) / 1e9 + self::ObservationSeconds;
        try {
            $steps = $this->observe($runtime, $plan, $deadline);
        } catch (InvalidArgumentException|RuntimeException) {
            return $this->refused('observation-unavailable');
        }

        $verified = hrtime(true) / 1e9;
        if ($steps === null || $verified >= $deadline) {
            return null;
        }

        return new PreparedCompleteServices(
            $create->id, $runtime->id, $runtime->node_id, $instance->id, $caller, $verified + self::FreshnessSeconds, $plan, $steps,
        );
    }

    /** @param array<string, mixed> $input */
    public function stillAdmitted(Instance $instance, InstanceRuntime $runtime, Operation $create, array $input,
        ?string $caller, PreparedCompleteServices $services): bool
    {
        $fresh = hrtime(true) / 1e9 < $services->expires && self::admittedCaller($create, $caller) && $caller === $services->caller
            && $create->id === $services->create && $instance->id === $services->instance && $runtime->id === $services->runtime
            && $runtime->node_id === $services->node && $runtime->power_state === InstanceRuntimePowerState::Running
            && $create->status === OperationStatus::Succeeded && $create->cancel_requested_at === null
            && ($create->result['services'] ?? null) !== 'seed' && ($create->result['fleet_start'] ?? null) !== 'background'
            && ($create->state['swamp_run_id'] ?? null) === 'engine-'.$create->id
            && ! isset($input['route_id']) && ! isset($input['route_create'])
            && ($input['direct_provisioning'] ?? null) === $services->provisioning
            && $this->placement($instance, $runtime, $create);
        if (! $fresh) {
            $this->refused('handover-revalidation');
        }

        return $fresh;
    }

    private function placement(Instance $instance, InstanceRuntime $runtime, Operation $create): bool
    {
        return $instance->status !== InstanceState::Removing && $instance->name !== 'default' && $instance->task_workspace_owner_id === null
            && $create->node_id === $runtime->node_id && $instance->node_id === $runtime->node_id && $create->target_id === $instance->id
            && $instance->placedOnAppDev() && $runtime->incus_project === 'orbit-instances' && $runtime->container_name === 'instance-'.$instance->id
            && ! $runtime->fleet_start_pending && ! NestedFleetIntent::cloneKeepsFleet($instance, $runtime) && ! $instance->routes()->exists();
    }

    /** @param array<string, mixed> $plan
     * @return array<string,array<string,mixed>>|null
     */
    private function observe(InstanceRuntime $runtime, array $plan, float $deadline): ?array
    {
        $node = $runtime->node_id;
        $read = fn (array $requests): ?array => $this->receipts->read($node, $requests, $deadline);
        $container = ValidatedData::object($plan['container']);
        $processes = $container['processes'] ?? [];
        if (($plan['database'] ?? null) !== null || ($plan['server_database'] ?? null) !== null || ($plan['server_valkey'] ?? null) !== null
            || ($container['units'] ?? null) !== []
            || ($container['web_config'] ?? null) !== null
            || ($container['php'] ?? null) !== null || ($container['php_cli_ini'] ?? null) !== null
            || data_get($container, 'workspace_ids.group') !== InstanceHostIntent::AppGid
            || data_get($container, 'workspace_ids.writer') !== InstanceHostIntent::AppUid
            || ! self::path($workspace = $container['workspace'] ?? null)) {
            return $this->refused('captured-services');
        }
        if (! is_array($processes) || count($processes) !== 1 || ! is_array($process = $processes[0] ?? null)
            || ! $this->supportedProcess($process)) {
            return $this->refused('captured-process');
        }
        if (! $this->receipts->available('instance.complete', $node,
            ['account.read', 'file.ensure', 'file.read', 'file.stat', 'git.config.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'],
            ['file.read.guest_entries', 'file.stat.guest_metadata', 'file.ensure.guest_metadata', 'systemd.manager.ensure_force_at',
                'systemd.unit.strict', 'systemd.unit.ensure_at', 'systemd.unit.read_at', 'systemd.unit.read_guest_diagnostics',
                UnitStability::GuestFeature])) {
            return $this->refused('capabilities');
        }
        $at = ['instance' => ['project' => $runtime->incus_project, 'name' => $runtime->container_name]];
        $unit = ValidatedData::string($process['name']);
        $unitPath = self::UnitRoot.'/'.$unit;
        $git = ['at' => [...$at, 'user' => 'agent'], 'key' => 'user.name'];
        $requests = [
            'mark' => ['file.read', ['at' => $at, 'path' => self::Mark, 'content' => ['offset' => 0, 'length' => 4096]]],
            'agent' => ['account.read', ['at' => $at, 'user' => 'agent']],
            'app' => ['account.read', ['at' => $at, 'user' => InstanceHostIntent::AppUser]],
            'old' => ['account.read', ['at' => $at, 'user' => 'orbit']],
            'git' => ['git.config.read', $git],
            'groups' => ['file.read', ['at' => $at, 'path' => '/etc/group', 'content' => ['offset' => 0, 'length' => 4096]]],
            'nested' => $this->entries($at, '/etc/orbit/apparmor-off'),
            'units' => $this->entries($at, self::UnitRoot),
            'processes' => $this->entries($at, self::ProcessRoot),
            'php-cli' => $this->entries($at, '/etc/orbit/php/php-cli.ini'),
            'unit' => ['file.read', ['at' => $at, 'path' => $unitPath]],
            'store' => $this->entries($at, self::PrivateStore),
            'runtime' => $this->entries($at, self::Runtime),
        ];
        $observed = $read($requests);
        if ($observed === null) {
            return $this->refused('initial-reads');
        }
        if (! $this->currentAccount($observed) || ($observed['nested']['state'] ?? null) !== 'absent') {
            return $this->refused('app-account');
        }
        if (
            ($observed['git']['present'] ?? null) !== true
            || ($observed['php-cli']['state'] ?? null) !== 'absent'
            || ($observed['unit']['state'] ?? null) !== 'absent'
            || ! is_string($mark = $this->content($observed['mark']))
            || data_get(json_decode($mark, true), 'instance_id') !== $plan['instance_id']
            || ! is_string($markDigest = $observed['mark']['sha256'] ?? null)) {
            return $this->refused('checkout-or-files');
        }
        $content = ValidatedData::string($process['content']);
        $storeType = $observed['store']['type'] ?? null;
        if ($storeType !== (self::nodeProcess($content) ? 'symlink' : 'directory')) {
            return $this->refused('node-store-process-shape');
        }
        $storeChanges = $this->storeChanges($read, $at, $observed, $runtime->instance_id);
        if ($storeChanges === null) {
            return $this->refused('node-store');
        }
        if (! $this->currentUnits($read, $at, $observed)) {
            return $this->refused(hrtime(true) / 1e9 >= $deadline ? 'existing-units-deadline' : 'existing-units');
        }
        $workspaceChanges = $this->workspace($read, $at, ValidatedData::string($workspace));
        if ($workspaceChanges === null) {
            return $this->refused(hrtime(true) / 1e9 >= $deadline ? 'workspace-deadline' : 'workspace-inventory');
        }
        $demand = $this->nodeDemand($read, $at, ValidatedData::string($workspace), $content);
        if ($demand === null) {
            return $this->refused('node-demand');
        }
        if (($storeChanges !== [] || $demand !== []) && ! $this->receipts->available('instance.complete', $node,
            $demand === [] ? [] : ['vite.node.select', 'vite.node.install'],
            [...($storeChanges === [] ? [] : ['file.ensure.guest_directory_publish_account', 'file.ensure.guest_directory_copy']),
                ...($demand === [] ? [] : ['file.read.guest_line_prefix', 'vite.node.guest_proxy'])])) {
            return $this->refused('node-capabilities');
        }
        $helper = ValidatedData::string(data_get(app(CloneStage::class)->payload($container, 'orbit'), 'bundle.node'));

        return $this->steps($at, $git, $unit, ValidatedData::integer($process['id']), $content, $helper, $markDigest, $workspaceChanges, [...$storeChanges, ...$demand]);
    }

    /**
     * @param  Fields  $at
     * @param  Fields  $git
     * @param  array<string, Fields>  $workspaceChanges
     * @param  array<string, Fields>  $storeChanges
     * @return array<string, Fields>
     */
    private function steps(array $at, array $git, string $unit, int $processId, string $content, string $helper, string $markDigest, array $workspaceChanges, array $storeChanges = []): array
    {
        $owner = ['uid' => 0, 'gid' => 0, 'mode' => '0644'];
        $file = static fn (string $path, string $text, string $mode): array => [
            'action' => 'file.ensure', 'input' => ['at' => $at, 'state' => 'file', 'path' => $path,
                'content' => ['blob' => ['content' => $text]], 'owner' => [...$owner, 'mode' => $mode]],
        ];
        $unitRequest = ['at' => $at, 'unit' => $unit, 'budget_ms' => 2000];

        return [
            'node-helper' => $file('/usr/local/libexec/orbit-instance-node-runtime.py', $helper, '0755'),
            ...$workspaceChanges,
            ...$storeChanges,
            'write-unit' => $file(self::UnitRoot.'/'.$unit, $content, '0644'),
            'reload-manager' => ['action' => 'systemd.manager.ensure', 'input' => ['at' => $at, 'reloaded' => true, 'force' => true, 'budget_ms' => 2000]],
            'start-unit' => ['action' => 'systemd.unit.ensure', 'input' => [...$unitRequest, 'strict' => true, 'enabled' => true, 'state' => 'running']],
            'check-mark' => ['action' => 'file.read', 'input' => ['at' => $at, 'path' => self::Mark], 'expect' => ['sha256' => $markDigest]],
            'check-git' => ['action' => 'git.config.read', 'input' => $git, 'expect' => ['present' => true]],
            'check-unit' => ['action' => 'systemd.unit.read', 'input' => [...$unitRequest, 'diagnostics' => true],
                'expect' => ['active_state' => 'active'], 'process_id' => $processId],
            // A unit that crash-loops reads `active` right after its start. The engine waits UnitStability::DelayMs after
            // `check-unit` and requires the restart count that read recorded; a change reports the member failure.
            'check-unit-stable' => ['action' => 'systemd.unit.read', 'input' => [...$unitRequest, 'stability' => true],
                'expect' => ['active_state' => 'active'], 'process_id' => $processId,
                'stable_after' => 'check-unit', 'delay_ms' => UnitStability::DelayMs],
        ];
    }

    private function refused(string $check): null
    {
        Log::debug('complete.scope.refused.'.$check);

        return null;
    }

    private static function admittedCaller(Operation $create, ?string $caller): bool
    {
        return $caller !== null && preg_match('/\Anode:[1-9][0-9]*\z/', $caller) === 1 && $caller === $create->triggered_by;
    }

    /** @param array<mixed> $process */
    private function supportedProcess(array $process): bool
    {
        return is_string($process['name'] ?? null)
            && preg_match('/\Aorbit-process-[a-zA-Z0-9._-]{1,140}[.]service\z/', $process['name']) === 1
            && is_int($process['id'] ?? null) && ($process['desired'] ?? 'running') === 'running'
            && ($process['environment'] ?? null) === null && is_string($process['content'] ?? null)
            && preg_match_all('/^ExecStart=/m', $process['content']) === 1
            && (preg_match('~^ExecStart="/usr/bin/sleep" "infinity"$~m', $process['content']) === 1
                || self::nodeProcess($process['content']))
            && preg_match_all('/^EnvironmentFile=.*$/m', $process['content'], $environment) === 1
            && $environment[0] === ['EnvironmentFile=-/srv/workspace/.env'];
    }

    private static function nodeProcess(string $content): bool
    {
        return preg_match('~^ExecStart="/opt/orbit-runtime/current/bin/node"(?: "[^"\r\n]*")+$~m', $content) === 1
            && preg_match('~^WorkingDirectory=/srv/workspace$~m', $content) === 1
            && ! str_contains($content, 'VP_NODE_VERSION=');
    }

    /**
     * @param  Read  $read
     * @param  Fields  $at
     * @return array<string, Fields>|null
     */
    private function nodeDemand(\Closure $read, array $at, string $workspace, string $unit): ?array
    {
        if (! self::nodeProcess($unit)) {
            return [];
        }
        if ($workspace !== '/srv/workspace') {
            return null;
        }
        $facts = $read([
            'node-pin' => $this->entries($at, $workspace.'/.node-version'),
            'nvm-pin' => $this->entries($at, $workspace.'/.nvmrc'),
            'manifest' => $this->entries($at, $workspace.'/package.json'),
            'environment' => ['file.read', ['at' => $at, 'path' => $workspace.'/.env', 'line_prefix' => 'VP_NODE_VERSION=']],
        ]);
        if ($facts === null) {
            return $this->refused('node-demand-reads');
        }
        if (($facts['nvm-pin']['state'] ?? null) !== 'absent' || ($facts['manifest']['state'] ?? null) !== 'absent') {
            return $this->refused('node-demand-alternate-pin');
        }
        if (($facts['environment']['state'] ?? null) !== 'absent' && ($facts['environment']['found'] ?? null) !== false) {
            return $this->refused('node-demand-environment-override');
        }
        $pin = $facts['node-pin'];
        if (($pin['type'] ?? null) !== 'file') {
            return $this->refused('node-demand-pin-kind');
        }
        $home = dirname(self::PrivateStore);
        $cache = $home.'/cache';
        $context = ['at' => $at, 'uid' => InstanceHostIntent::AppUid, 'gid' => InstanceHostIntent::AppGid,
            'home' => InstanceHostIntent::AppHome, 'store' => $home, 'cache' => $cache,
            'directory' => $workspace, 'vite' => self::Runtime.'/bin/vp'];

        return [
            'node-cache' => ['action' => 'file.ensure', 'input' => ['at' => $at, 'state' => 'directory', 'path' => $cache,
                'owner' => ['uid' => InstanceHostIntent::AppUid, 'gid' => InstanceHostIntent::AppGid, 'mode' => '0775']]],
            'node-select' => ['action' => 'vite.node.select', 'input' => $context,
                'expect' => ['source' => '.node-version'], 'capture' => 'node_version'],
            'node-install' => ['action' => 'vite.node.install', 'input' => ['context' => $context],
                'from_step' => 'node-select', 'receipt_expect' => ['integer_changes' => true]],
        ];
    }

    /** @param Observations $observed */
    private function currentAccount(array $observed): bool
    {
        $groups = $this->content($observed['groups']);
        if ($groups === null || ($observed['old']['state'] ?? null) !== 'absent'
            || ($observed['app']['uid'] ?? null) !== InstanceHostIntent::AppUid
            || ($observed['app']['gid'] ?? null) !== InstanceHostIntent::AppGid
            || ($observed['agent']['uid'] ?? null) !== InstanceHostIntent::AgentUid) {
            return false;
        }
        $agentMember = false;
        foreach (explode("\n", $groups) as $line) {
            $fields = explode(':', $line);
            if (count($fields) !== 4) {
                continue;
            }
            [$name, , $gid, $members] = $fields;
            if ($name === 'work' || $gid === '1000') {
                return false;
            }
            $agentMember = $agentMember || ($name === 'www-data' && in_array('agent', explode(',', $members), true));
        }

        return $agentMember;
    }

    /** @param Read $read
     * @param  array<string,mixed>  $at
     * @param  Observations  $observed
     */
    private function currentUnits(\Closure $read, array $at, array $observed): bool
    {
        $units = $this->names($observed['units']);
        $processes = $this->names($observed['processes'], allowAbsent: true);
        if ($units === null || $processes !== []) {
            $this->refused('existing-unit-inventory');

            return false;
        }
        if (! $this->accountUnitFiles($read, $at, self::UnitRoot, $units)) {
            $this->refused('existing-unit-account-files');

            return false;
        }
        $requests = [];
        foreach ($units as $unit) {
            if (str_starts_with($unit, 'orbit-process-')) {
                $this->refused('existing-process-unit');

                return false;
            }
            if (preg_match('/\Aorbit-[a-zA-Z0-9@_.:-]{1,140}[.](service|timer|socket)\z/', $unit) === 1) {
                $requests[$unit] = ['systemd.unit.read', ['at' => $at, 'unit' => $unit, 'budget_ms' => 1500]];
            }
        }
        if ($requests === []) {
            return true;
        }
        $answers = $read($requests);
        if ($answers === null) {
            $this->refused('existing-unit-state-read');

            return false;
        }
        foreach ($answers as $answer) {
            if (($answer['unit_file_state'] ?? null) === 'enabled' && ($answer['active_state'] ?? null) !== 'active') {
                $this->refused('existing-unit-inactive');

                return false;
            }
        }

        return true;
    }

    /** @param Read $read
     * @param  array<string,mixed>  $at
     * @param  list<string>  $names
     */
    private function accountUnitFiles(\Closure $read, array $at, string $root, array $names): bool
    {
        $paths = array_map(static fn (string $name): string => $root.'/'.$name, $names);
        $visited = 0;
        while ($paths !== []) {
            $visited += count($paths);
            if ($visited > self::InventoryLimit) {
                return false;
            }
            $requests = [];
            foreach ($paths as $path) {
                $requests[$path] = $this->entries($at, $path);
            }
            $listings = $read($requests);
            if ($listings === null) {
                return false;
            }
            $paths = [];
            $files = [];
            foreach ($listings as $path => $listing) {
                if (($listing['type'] ?? null) === 'file') {
                    $files[$path] = ['file.read', ['at' => $at, 'path' => $path, 'content' => ['offset' => 0, 'length' => 4096]]];
                } elseif (($listing['type'] ?? null) === 'directory') {
                    $children = $this->names($listing);
                    if ($children === null) {
                        return false;
                    }
                    foreach ($children as $child) {
                        $paths[] = $path.'/'.$child;
                    }
                }
            }
            $texts = $files === [] ? [] : $read($files);
            if ($texts === null) {
                return false;
            }
            foreach ($texts as $text) {
                $body = $this->content($text);
                if ($body === null || preg_match('~^(?:User=orbit|Group=(?:orbit|work))$|/home/orbit~m', $body)) {
                    return false;
                }
            }
        }

        return true;
    }

    /**
     * @param  Read  $read
     * @param  Fields  $at
     * @param  Observations  $observed
     * @return array<string, Fields>|null
     */
    private function storeChanges(\Closure $read, array $at, array $observed, int $instance): ?array
    {
        if (($observed['store']['type'] ?? null) === 'directory') {
            $node = $read(['node' => $this->entries($at, self::PrivateStore.'/node')]);

            return $node !== null && $this->preparedStore($read, $at, [...$observed, ...$node]) ? [] : null;
        }
        $inherited = ($observed['store']['type'] ?? null) === 'symlink';
        if (! $inherited && ($observed['store']['state'] ?? null) !== 'absent') {
            return null;
        }
        $staged = self::PrivateStore.'.complete-'.$instance;
        $checks = $read([
            'staged' => $this->entries($at, $staged),
            'home' => $this->stat($at, dirname(self::PrivateStore)),
            ...($inherited ? ['inherited' => $this->stat($at, self::PrivateStore)] : []),
        ]);
        $homeMode = data_get($checks, 'home.metadata.mode');
        if ($checks === null || ($checks['staged']['state'] ?? null) !== 'absent'
            || ($checks['home']['kind'] ?? null) !== 'directory'
            || ! is_string($homeMode)
            || ! ((data_get($checks, 'home.metadata.uid') === InstanceHostIntent::AppUid && (octdec($homeMode) & 0300) === 0300)
                || (data_get($checks, 'home.metadata.gid') === InstanceHostIntent::AppGid && (octdec($homeMode) & 0030) === 0030))) {
            return null;
        }
        $previous = data_get($checks, 'inherited.metadata.revision');
        if ($inherited && (($checks['inherited']['kind'] ?? null) !== 'symlink' || ! is_array($previous))) {
            return null;
        }
        $sources = $this->recipeVersions($read, $at, $observed['runtime']);
        if ($sources === null) {
            return null;
        }
        $owner = ['uid' => InstanceHostIntent::AppUid, 'gid' => InstanceHostIntent::AppGid];
        $directory = static fn (string $path): array => ['action' => 'file.ensure', 'input' => [
            'at' => $at, 'state' => 'directory', 'path' => $path, 'owner' => [...$owner, 'mode' => '2770'],
        ]];
        $steps = ['store-stage' => $directory($staged), 'store-node' => $directory($staged.'/node')];
        foreach ($sources as $version => $source) {
            $steps['store-copy-'.str_replace('.', '-', $version)] = ['action' => 'file.ensure', 'input' => [
                'at' => $at, 'state' => 'copy_directory', 'copy' => ['source' => $source, 'path' => $staged.'/node/'.$version, ...$owner],
            ]];
        }
        [$action, $stat] = $this->stat($at, $staged);

        return [
            ...$steps,
            'store-stage-revision' => ['action' => $action, 'input' => $stat, 'expect' => ['kind' => 'directory'], 'capture' => 'directory_revision'],
            'store-publish' => ['action' => 'file.ensure', 'from_step' => 'store-stage-revision', 'input' => [
                'at' => $at, 'state' => 'publish_directory', 'publication' => [
                    'path' => self::PrivateStore, 'staged' => $staged, ...$owner,
                    ...($inherited ? ['replacing' => $previous] : []),
                ],
            ]],
            'store-retire-stage' => ['action' => 'file.ensure', 'cleanup_after' => 'store-stage', 'input' => [
                'at' => $at, 'state' => 'absent', 'path' => $staged, 'recursive' => true,
            ]],
        ];
    }

    /** @param Read $read
     * @param  array<string,mixed>  $at
     * @param  Observations  $observed
     */
    private function preparedStore(\Closure $read, array $at, array $observed): bool
    {
        $store = $this->names($observed['store']);
        $versions = $this->names($observed['node']);
        if ($store === null || ! in_array('node', $store, true) || $versions === null) {
            return false;
        }
        $sources = $this->recipeVersions($read, $at, $observed['runtime']);
        if ($sources === null) {
            return false;
        }
        $requests = [];
        foreach ($sources as $version => $_) {
            if (! in_array($version, $versions, true)) {
                return false;
            }
            $requests[$version] = $this->entries($at, self::PrivateStore.'/node/'.$version);
        }
        $locals = $requests === [] ? [] : $read($requests);

        return $locals !== null && array_all($locals, fn (array $value): bool => $this->names($value) !== null);
    }

    /**
     * @param  Read  $read
     * @param  Fields  $at
     * @param  Fields  $observedRuntime
     * @return array<string,string>|null
     */
    private function recipeVersions(\Closure $read, array $at, array $observedRuntime): ?array
    {
        $runtime = $this->runtimeDirectory(self::Runtime, $observedRuntime);
        if ($runtime === null) {
            return null;
        }
        $sharedHome = $runtime.'/vite-plus-home';
        $recipe = $read(['recipe' => $this->entries($at, $sharedHome)]);
        $sharedHome = $recipe === null ? null : $this->runtimeDirectory($sharedHome, $recipe['recipe']);
        if ($sharedHome === null) {
            return null;
        }
        $shared = $sharedHome.'/js_runtime/node';
        $inventory = $read(['versions' => $this->entries($at, $shared)]);
        $sharedVersions = $inventory === null ? null : $this->names($inventory['versions']);
        if ($sharedVersions === null) {
            return null;
        }
        $requests = [];
        foreach ($sharedVersions as $version) {
            if (preg_match('/\A[0-9]+[.][0-9]+[.][0-9]+\z/', $version) === 1) {
                $requests[$version] = ['file.stat', ['at' => $at, 'path' => $shared.'/'.$version.'/bin/node', 'revision' => true]];
            }
        }
        if ($requests === []) {
            return [];
        }
        $versionsWithBinaries = $read($requests);
        if ($versionsWithBinaries === null) {
            return null;
        }
        $sources = [];
        foreach ($versionsWithBinaries as $version => $versionBin) {
            if (($versionBin['kind'] ?? null) === 'symlink') {
                return null;
            }
            if (($versionBin['kind'] ?? null) === 'file') {
                $sources[$version] = $shared.'/'.$version;
            }
        }

        return $sources;
    }

    /** @param Fields $reply */
    private function runtimeDirectory(string $path, array $reply): ?string
    {
        if (($reply['type'] ?? null) === 'symlink') {
            $target = data_get($reply, 'listing.target');
            if (! is_string($target)) {
                return null;
            }
            $path = str_starts_with($target, '/') ? $target : dirname($path).'/'.$target;
        } elseif (($reply['type'] ?? null) !== 'directory') {
            return null;
        }

        return self::path($path) && str_starts_with($path, '/opt/orbit-runtime/') ? $path : null;
    }

    /** @param Read $read
     * @param  array<string,mixed>  $at
     * @return array<string,array<string,mixed>>|null
     */
    private function workspace(\Closure $read, array $at, string $workspace): ?array
    {
        $frontier = [$workspace => [false, []]];
        $changes = [];
        $changedInodes = [];
        $visited = 0;
        while ($frontier !== []) {
            $visited += count($frontier);
            if ($visited > self::InventoryLimit) {
                return $this->refused('workspace-entry-budget');
            }
            $requests = [];
            foreach (array_keys($frontier) as $path) {
                if (! self::path($path)) {
                    return $this->refused('workspace-path');
                }
                $requests['stat:'.$path] = $this->stat($at, $path);
                $requests['list:'.$path] = $this->entries($at, $path);
            }
            $inventory = $read($requests);
            if ($inventory === null) {
                return $this->refused('workspace-read-batch');
            }
            $next = [];
            $artisans = [];
            $directories = [];
            foreach ($frontier as $path => [$runtime, $candidates]) {
                $stat = $inventory['stat:'.$path];
                $listing = $inventory['list:'.$path];
                if (($stat['status'] ?? null) === 'absent') {
                    if ($path === $workspace || ($listing['state'] ?? null) !== 'absent') {
                        return $this->refused('workspace-entry-changed');
                    }

                    continue;
                }
                $kind = $stat['kind'] ?? null;
                if (($listing['type'] ?? null) !== $kind || ($path === $workspace && $kind !== 'directory')) {
                    return $this->refused('workspace-kind');
                }
                if ($kind === 'directory') {
                    $runtime = $runtime || in_array([], $candidates, true);
                    $names = $this->names($listing);
                    if ($names === null) {
                        return $this->refused('workspace-directory-list');
                    }
                    $directories[$path] = [$runtime, $candidates, $names];
                    if (! $runtime && in_array('artisan', $names, true)) {
                        $artisans[$path] = $this->stat($at, $path.'/artisan');
                    }
                }
                $bits = data_get($stat, 'metadata.mode');
                $uid = data_get($stat, 'metadata.uid');
                $links = data_get($stat, 'metadata.links');
                if (! is_string($bits) || preg_match('/\A[0-7]{4}\z/', $bits) !== 1 || ! is_int($uid) || ! is_int($links)) {
                    return $this->refused('workspace-permissions');
                }
                $mode = octdec($bits);
                $give = ($runtime ? $uid !== InstanceHostIntent::AppUid : $uid === InstanceHostIntent::AppUid)
                    && ($kind === 'directory' || $links === 1);
                $owner = $runtime ? InstanceHostIntent::AppUid : InstanceHostIntent::AgentUid;
                $desired = $mode;
                if ($give && ! $runtime && $kind === 'file') {
                    $desired &= ~06000;
                }
                if ($kind === 'directory') {
                    $desired |= 0070;
                } elseif ($kind === 'file' && ($mode & 0060) !== 0060) {
                    $desired |= 0060 | (($mode & 0111) !== 0 ? 0010 : 0);
                }
                if ($give || $desired !== $mode) {
                    $revision = data_get($stat, 'metadata.revision');
                    if (! is_array($revision) || ! is_int($revision['device'] ?? null) || ! is_int($revision['inode'] ?? null)) {
                        return $this->refused('workspace-revision');
                    }
                    $inode = $revision['device'].':'.$revision['inode'];
                    if (isset($changedInodes[$inode])) {
                        continue;
                    }
                    $changedInodes[$inode] = true;
                    $changes['workspace-'.count($changes)] = ['action' => 'file.ensure', 'input' => [
                        'at' => $at, 'state' => 'metadata', 'path' => $path,
                        'from_revision' => $revision,
                        ...($give ? ['uid' => $owner] : []),
                        ...(in_array($kind, ['directory', 'file'], true) ? ['mode' => sprintf('%04o', $desired)] : []),
                    ]];
                }
            }
            $artisanStats = $artisans === [] ? [] : $read($artisans);
            if ($artisanStats === null) {
                return $this->refused('workspace-artisan-reads');
            }
            foreach ($directories as $path => [$runtime, $candidates, $names]) {
                if (($artisanStats[$path]['kind'] ?? null) === 'file') {
                    $candidates = [...$candidates, ['storage'], ['bootstrap', 'cache']];
                }
                foreach ($names as $name) {
                    $rest = [];
                    foreach ($candidates as $candidate) {
                        if ($candidate !== [] && $candidate[0] === $name) {
                            $rest[] = array_slice($candidate, 1);
                        }
                    }
                    $next[$path.'/'.$name] = [$runtime, $rest];
                }
            }
            $frontier = $next;
        }

        return $changes;
    }

    /** @param array<string,mixed> $at
     * @return Request
     */
    private function entries(array $at, string $path): array
    {
        return ['file.read', ['at' => $at, 'path' => $path, 'entries' => ['limit' => 64]]];
    }

    /** @param array<string,mixed> $at
     * @return Request
     */
    private function stat(array $at, string $path): array
    {
        return ['file.stat', ['at' => $at, 'path' => $path, 'revision' => true, 'metadata' => true]];
    }

    /** @param array<string,mixed> $reply
     * @return list<string>|null
     */
    private function names(array $reply, bool $allowAbsent = false): ?array
    {
        if ($allowAbsent && ($reply['state'] ?? null) === 'absent') {
            return [];
        }
        $names = data_get($reply, 'listing.names');
        if (($reply['type'] ?? null) !== 'directory' || data_get($reply, 'listing.truncated') !== false || ! is_array($names)) {
            return null;
        }
        $valid = [];
        foreach ($names as $name) {
            if (! is_string($name) || $name === '' || in_array($name, ['.', '..'], true)
                || str_contains($name, '/') || preg_match('/[[:cntrl:]]/', $name)) {
                return null;
            }
            $valid[] = $name;
        }

        return $valid;
    }

    /** @param array<string,mixed> $reply */
    private function content(array $reply): ?string
    {
        $raw = data_get($reply, 'content.base64');
        if (! is_string($raw) || ($reply['size'] ?? 4097) > 4096) {
            return null;
        }
        $bytes = base64_decode($raw, true);

        return $bytes === false ? null : $bytes;
    }

    private static function path(mixed $path): bool
    {
        return is_string($path) && strlen($path) <= 2048 && preg_match('~\A/(?:[^/\x00\r\n]+/)*[^/\x00\r\n]+\z~', $path) === 1
            && ! in_array('.', explode('/', $path), true) && ! in_array('..', explode('/', $path), true);
    }
}
