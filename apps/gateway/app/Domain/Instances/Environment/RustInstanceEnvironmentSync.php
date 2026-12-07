<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/**
 * Binds a host environment sync to its Rust receipt graph: a development checkout or a production home (a host release's
 * account, or a production Instance with no release yet). The serving release container keeps its own control path.
 * There is no Swamp path: a Node that cannot run the graph is refused before anything is recorded.
 */
final readonly class RustInstanceEnvironmentSync
{
    public const string Kind = 'instance.sync_environment';

    public const string Write = 'write-environment';

    public const string WriteTesting = 'write-testing';

    /** The step-name prefix of the production runtime refresh: a failure there is `env.runtime_refresh_failed`. */
    public const string Refresh = 'refresh-';

    private const string Group = 'orbit-env';

    private const array Actions = ['account.ensure', 'account.read', 'file.ensure', 'file.read'];

    private const array Features = ['account.ensure_assigned', 'account.read_group', 'file.ensure.account', 'file.ensure_metadata'];

    public function __construct(
        private StartOperationAction $operations,
        private RustReceiptPlan $receipts,
        private NativeInstanceEnvironmentSync $sync,
        private MachineBus $bus,
    ) {}

    /**
     * @param  array<string,mixed>  $input
     *
     * @throws ResourceOperationException `env.executor_unavailable` when the Node cannot run the graph, `env.file_unsafe` when the
     *                                    account or a target file is not one the sync may write.
     */
    public function admit(InstanceEnvironmentContext $context, array $input, ?string $caller, ?string $requestId): Operation
    {
        $plan = ValidatedData::object($input['direct_environment']);
        $node = $context->nodeId;
        $runtime = $plan['runtime'] === null ? null : ValidatedData::object($plan['runtime']);
        [$actions, $features] = $this->requirements($runtime);
        if ($context->productionContainer || ! $this->receipts->available(self::Kind, $node, $actions, $features, owned: true)) {
            throw new ResourceOperationException('env.executor_unavailable', 'The Instance Node\'s executor cannot synchronize this environment. Converge the Node and try again.', 409);
        }

        $user = $context->executionUser;
        $root = $user === 'root';
        $paths = ['file' => $context->path.'/.env', ...($plan['testing'] === null ? [] : ['testing' => $context->path.'/.env.testing'])];
        $facts = $this->receipts->read($node, [
            'user' => ['account.read', ['user' => $user]],
            'group' => ['account.read', ['group' => self::Group]],
            ...array_map(static fn (string $path): array => ['file.read', ['path' => $path]], $paths),
        ]);
        if ($facts === null) {
            throw new ResourceOperationException('env.executor_unavailable', 'The Instance Node\'s executor did not answer. Try again.', 409);
        }
        $uid = $facts['user']['uid'] ?? null;
        if (($facts['user']['state'] ?? null) !== 'present' || ($facts['user']['user'] ?? null) !== $user || ! is_int($uid)
            || ($root ? $uid !== 0 : $uid <= 0)) {
            throw new ResourceOperationException('env.file_unsafe', 'The Instance account cannot be read.', 409);
        }
        $gid = null;
        if (($facts['group']['state'] ?? null) === 'group') {
            $gid = $facts['group']['gid'] ?? null;
            if (($facts['group']['group'] ?? null) !== self::Group || ! is_int($gid) || $gid <= 0) {
                throw new ResourceOperationException('env.file_unsafe', 'The orbit-env group cannot be read.', 409);
            }
        } elseif (($facts['group']['state'] ?? null) !== 'absent') {
            throw new ResourceOperationException('env.file_unsafe', 'The orbit-env group cannot be read.', 409);
        }
        foreach (array_keys($paths) as $name) {
            $file = $facts[$name];
            $type = $file['type'] ?? null;
            // Absent, a link the write replaces without following it, or a plain file of the account (any owner for root).
            if (($file['state'] ?? null) !== 'absent' && $type !== 'symlink' && ($type !== 'file' || (! $root && ($file['uid'] ?? null) !== $uid))) {
                throw new ResourceOperationException('env.file_unsafe', 'An environment file is not a plain file of the Instance account.', 409);
            }
        }

        $operation = $this->operations->execute(self::Kind, 'instance', $context->instanceId, $node,
            $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $context->instanceId), start: false);
        $group = ['group' => self::Group, ...($gid === null ? [] : ['gid' => $gid])];
        $steps = [
            'ensure-environment-group' => [
                'action' => 'account.ensure', 'input' => ['state' => 'group', 'group' => self::Group, 'presence' => 'present', ...($gid === null ? ['assign' => true] : ['gid' => $gid])],
            ],
            'read-environment-group' => [
                'action' => 'account.read', 'input' => ['group' => self::Group], 'expect' => ['state' => 'group', ...$group],
            ],
        ];
        $files = [self::Write => [$paths['file'], ValidatedData::string($plan['sha256'])]];
        if (isset($paths['testing'])) {
            $files[self::WriteTesting] = [$paths['testing'], ValidatedData::string(ValidatedData::object($plan['testing'])['sha256'])];
        }
        foreach ($files as $name => [$path, $digest]) {
            $content = ['blob' => ['sha256' => $digest]];
            // The account writes its own file, so no root write follows a link it placed; root itself writes as root.
            $steps[$name] = ['action' => 'file.ensure', 'input' => $root
                ? ['state' => 'file', 'path' => $path, 'owner' => ['user' => 'root', 'group' => self::Group, 'mode' => '0640'], 'content' => $content]
                : ['state' => 'account_file', 'path' => $path, 'user' => $user, 'uid' => $uid, 'mode' => '0640', 'content' => $content]];
            $steps[$name.'-group'] = ['action' => 'file.ensure',
                'input' => ['state' => 'metadata', 'path' => $path, 'owner' => ['user' => $user, 'group' => self::Group, 'mode' => '0640']]];
            $steps[$name.'-verify'] = ['action' => 'file.read', 'input' => ['path' => $path],
                'expect' => ['state' => 'present', 'type' => 'file', 'uid' => $uid, ...($gid === null ? [] : ['gid' => $gid]), 'mode' => '0640', 'sha256' => $digest]];
        }
        $this->receipts->bind($operation, [...$steps, ...$this->refresh($runtime)]);

        return $operation;
    }

    /** What the serving-release planner needs from the Node's executor (`instance_fleet/instance_sync_environment.rs`). */
    private const array ReleaseActions = ['account.read', 'file.read', 'file.ensure', 'git.worktree.read', 'incus.instance.read',
        'laravel.config.cache', 'systemd.unit.read', 'systemd.unit.restart'];

    private const array ReleaseFeatures = ['file.read_at', 'file.read_content', 'file.read_link_revision', 'file.read.guest_dotenv_keys',
        'git.worktree.tracked', 'git.at_safe_directory', 'incus.instance.read_devices', 'systemd.unit.read_at', 'systemd.unit.restart_at',
        'file.ensure.guest_path_guard'];

    /**
     * Binds a sync of the serving release container to the engine's dynamic planner, which checks the release, every target
     * file and every key before its first write. The input carries what it needs and no value: the Process units that
     * restart on deploy, the keys Orbit may replace, and the SQL proxy devices the release must still hold.
     *
     * @param  array<string,mixed>  $input
     *
     * @throws ResourceOperationException `env.executor_unavailable` when the Node cannot run the planner
     */
    public function admitRelease(InstanceEnvironmentContext $context, Instance $instance, array $input, ?string $caller, ?string $requestId): Operation
    {
        $plan = ValidatedData::object($input['direct_environment']);
        if (! $this->receipts->available(self::Kind, $context->nodeId, self::ReleaseActions, self::ReleaseFeatures, owned: true)) {
            throw new ResourceOperationException('env.executor_unavailable', 'The Instance Node\'s executor cannot synchronize this release. Converge the Node and try again.', 409);
        }
        $renderer = app(SystemdProcessRenderer::class);
        $units = Process::query()->whereIn('owner_type', Instance::morphTypes())->where('owner_id', $instance->id)
            ->where('status', 'active')->where('desired_state', 'running')->where('restart_on_deploy', true)->orderBy('id')->get()
            ->map(fn (Process $process): array => ['id' => $process->id, 'unit' => $renderer->unitName($process)])->values()->all();
        $devices = [];
        $members = isset($plan['release_members']) ? ValidatedData::stringList($plan['release_members']) : null;
        foreach ($this->sync->sqlRoutes($context, $members) as $row) {
            $devices['orbit-sql-'.$row['target_id']] = ['type' => 'proxy', 'bind' => 'instance',
                'listen' => 'tcp:'.$row['listen'].':'.$row['port'], 'connect' => 'tcp:'.$row['host'].':'.$row['port']];
        }
        $input['release_sync'] = ['laravel' => $instance->source_is_laravel === true, 'units' => $units,
            'managed_keys' => array_values(array_unique([...ValidatedData::stringList($plan['keys']), ...ValidatedData::stringList($plan['owned_keys'])])),
            'sql_devices' => $devices === [] ? (object) [] : $devices];
        $operation = $this->operations->execute(self::Kind, 'instance', $context->instanceId, $context->nodeId,
            $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $context->instanceId), start: false);
        $this->receipts->bind($operation, [], dynamic: true);

        return $operation;
    }

    /** @param array<string,mixed>|null $runtime
     * @return array{0:list<string>,1:list<string>}
     */
    private function requirements(?array $runtime): array
    {
        $actions = self::Actions;
        $features = self::Features;
        if ($runtime !== null) {
            if ($runtime['config'] !== null) {
                $actions[] = 'laravel.config.cache';
                $features[] = 'laravel.config.cache_node';
            }
            if ($runtime['fpm_service'] !== null) {
                $actions[] = 'systemd.unit.signal';
            }
            foreach (is_array($runtime['processes']) ? $runtime['processes'] : [] as $process) {
                $actions[] = ValidatedData::object($process)['runtime'] === 'docker' ? 'docker.container.restart' : 'systemd.unit.restart';
            }
        }

        return [array_values(array_unique($actions)), $features];
    }

    /**
     * A production home's runtime, in the order the SSH sync ran it: the existing config cache of the release, the PHP-FPM
     * reload (its unit's `ExecReload` is `kill -USR2 $MAINPID`), then each running Process that restarts on deploy.
     *
     * @param  array<string,mixed>|null  $runtime
     * @return array<string,array<string,mixed>>
     */
    private function refresh(?array $runtime): array
    {
        if ($runtime === null) {
            return [];
        }
        $steps = [];
        if ($runtime['config'] !== null) {
            $config = ValidatedData::object($runtime['config']);
            $steps[self::Refresh.'config'] = ['action' => 'laravel.config.cache', 'budget_ms' => 150_000, 'input' => [
                'application' => ValidatedData::string($config['application']), 'php' => '/usr/bin/php'.ValidatedData::string($config['version']),
                'user' => ValidatedData::string($config['user']), 'timeout_seconds' => 120]];
        }
        if ($runtime['fpm_service'] !== null) {
            $steps[self::Refresh.'fpm'] = ['action' => 'systemd.unit.signal',
                'input' => ['unit' => ValidatedData::string($runtime['fpm_service']), 'signal' => 'SIGUSR2', 'budget_ms' => 60_000]];
        }
        foreach (is_array($runtime['processes']) ? $runtime['processes'] : [] as $process) {
            $process = ValidatedData::object($process);
            $name = ValidatedData::string($process['name']);
            $steps[self::Refresh.'process-'.ValidatedData::integer($process['id'])] = $process['runtime'] === 'docker'
                ? ['action' => 'docker.container.restart', 'budget_ms' => 150_000, 'input' => ['name' => $name, 'timeout_seconds' => 120]]
                : ['action' => 'systemd.unit.restart', 'budget_ms' => 150_000, 'input' => ['unit' => $name, 'budget_ms' => 120_000]];
        }

        return $steps;
    }

    /** Re-render against the admitted digest immediately before the worker claims the start. */
    public function publish(Operation $operation): bool
    {
        if ($operation->kind !== self::Kind || ! RustReceiptPlan::owns($operation) || $operation->status !== OperationStatus::Queued
            || $operation->cancel_requested_at !== null) {
            return true;
        }
        try {
            $files = $this->sync->admittedFiles($operation);
        } catch (ResourceOperationException $error) {
            DB::transaction(static function () use ($operation, $error): void {
                $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                if ($current->status === OperationStatus::Queued && $current->cancel_requested_at === null) {
                    $now = now()->getTimestampMs();
                    app(NativeInstanceEnvironmentProjection::class)->apply($current, [
                        ...(new EngineRun($operation->id, [], $now, $now))->times(),
                        'status' => OperationStatus::Failed->value, 'error_code' => $error->errorCode, 'result' => [],
                    ]);
                }
            });

            return ! $operation->refresh()->status->terminal();
        }
        $node = ValidatedData::integer($operation->node_id);
        $plan = ValidatedData::object($operation->input['direct_environment']);
        $reference = $this->bus->putContent($node, $files['content']);
        if ($reference['sha256'] !== $plan['sha256']) {
            throw new RuntimeException('engine.environment_content_mismatch');
        }
        if ($files['testing'] !== null) {
            $testing = $this->bus->putContent($node, $files['testing']['content']);
            if ($testing['sha256'] !== ValidatedData::object($plan['testing'])['sha256']) {
                throw new RuntimeException('engine.environment_content_mismatch');
            }
        }

        return true;
    }
}
