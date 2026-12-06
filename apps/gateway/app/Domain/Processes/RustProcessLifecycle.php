<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineRun;
use App\Domain\Metrics\RustMetricsEnableAdmission;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Support\ValidatedData;
use LogicException;
use SensitiveParameter;
use SodiumException;

/**
 * Selects and binds the signed host-unit steps within ordinary Process admission. `process.create` of a Node-owned systemd
 * unit or Docker container runs only on the executor (docs/cli/process/create.mmd): a Node that cannot run it refuses with
 * 409 `process.executor_unavailable` before anything is recorded. Update and destroy keep their opt-in plans.
 */
final readonly class RustProcessLifecycle
{
    public const array Kinds = ['process.create', 'process.destroy', 'process.update'];

    /** The controls that run as receipt plans for a Node's own Process (docs/cli/process/engine/start.mmd). */
    public const array ControlKinds = ['process.start', 'process.stop', 'process.restart'];

    public const array ContainerControlReadFeatures = [...ProcessControlEngineFlow::ContainerReadFeatures, 'docker.container.read_membership'];

    public const array ContainerConvergeFeatures = [...ProcessControlEngineFlow::ContainerFeatures, 'docker.container.parity_expected_id'];

    public const array ContainerRestartFeatures = [...ProcessControlEngineFlow::ContainerRestartFeatures, 'docker.container.restart_by_id'];

    private const int Budget = 20_000;

    /** The executor actions and features a Node reports to run `process.create`; a started unit also needs the stability read. */
    public const array CreateActions = ['account.read', 'file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'];

    public const array CreateFeatures = ['systemd.unit.strict_parity', 'systemd.manager.ensure_files', 'systemd.manager.ensure_force', 'file.ensure.owner_line'];

    /** A managed environment file also needs the sealed write, and the Node's recipient key. */
    public const string EnvironmentAction = 'file.sealed.ensure';

    /** The executor actions and features a Node reports to create a Process container. */
    public const array ContainerActions = ['docker.image.pull', 'docker.container.process.create', 'docker.container.read', 'docker.container.ensure'];

    public const array ContainerFeatures = ['docker.container.expected_id', 'docker.container.stop_expected'];

    /** The key the executor opens a sealed box with (docs/reference/executor.md#the-database-recipient-key). */
    private const string RecipientPath = '/etc/orbit/executor/database.key';

    /** How long a pull may take, and each other Docker request. */
    private const int PullSeconds = 300;

    private const int DockerSeconds = 60;

    public function __construct(private RustReceiptPlan $receipts, private ProcessOperationSecrets $secrets, private ProcessTargetResolver $targets) {}

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(string $kind, Process $process, array $input, bool $commandUpdate): array
    {
        if ($kind === 'process.create') {
            return $this->createSteps($process, $input);
        }
        if (in_array($kind, self::ControlKinds, true)) {
            return $this->controlSteps($kind, $process, $input);
        }
        if (($kind !== 'process.destroy' && $kind !== 'process.update')
            || ! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)
            || $process->owner_type !== Node::class || $process->owner_id !== $input['node_id']
            || $process->source_definition_id !== null || isset($process->runtime_config['preset'])
            || $input['runtime'] !== 'systemd' || $input['variant'] !== 'systemd' || $input['on_demand'] !== false
            || $input['preserve_record'] !== false
            || isset($input['container']) || isset($input['retired_runtime'])) {
            return [];
        }
        if (! match ($kind) {
            'process.destroy' => $process->status === LifecycleStatus::Active && $input['desired'] === 'running',
            'process.update' => $commandUpdate && $input['desired'] === 'running' && $input['activation_pending'] === true
                && $input['required_mount_paths'] === [],
        }) {
            return [];
        }
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        if ($node->platform !== 'linux' || $node->status !== LifecycleStatus::Active || $node->placementEnvironment() !== 'development') {
            return [];
        }
        $features = ['systemd.unit.strict_parity', 'systemd.manager.ensure_files'];
        $features = [...$features, ...match ($kind) {
            'process.destroy' => ['systemd.unit.read_runtime', 'systemd.unit.ensure_reset_failed'],
            'process.update' => ['systemd.manager.ensure_force', 'systemd.unit.ensure_try_restart', 'file.read_root'],
        }];
        if (! $this->receipts->available($kind, $node->id, ['file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'], $features)) {
            return [];
        }
        $unit = ValidatedData::string($input['name']);
        if ($kind === 'process.destroy') {
            return self::destroy($unit, $process->id);
        }
        $target = $this->targets->forInstallation($process);
        $material = ValidatedData::object($this->secrets->materialFor($process, $target, $input)->value);
        if ($material['environment'] !== '# Orbit Process '.$process->id."\n") {
            return [];
        }

        return self::install($kind, $unit, $process->id, ValidatedData::string($material['content']));
    }

    /**
     * Whether `process.create` runs on the executor: a Node-owned systemd unit or Docker container with no container
     * placement, Vite plan, preset, Project definition, on-demand start or retired runtime. A Database Server's container
     * (with its health check) is made by `database.server_create`, never here. Every other create keeps its Swamp workflow
     * until its slice moves.
     *
     * @param  array<string,mixed>  $input
     */
    public static function engineCreate(Process $process, array $input): bool
    {
        $runtime = $input['runtime'] ?? null;

        return $process->owner_type === Node::class && $process->owner_id === ($input['node_id'] ?? null)
            && in_array($runtime, ['systemd', 'docker'], true) && ($input['variant'] ?? null) === $runtime
            && ! isset($input['container']) && ! isset($input['vite_plan']) && ($input['vite'] ?? null) === null
            && ! isset($process->runtime_config['preset']) && $process->source_definition_id === null
            && ($input['on_demand'] ?? null) === false && ! isset($input['retired_runtime'])
            && ($runtime === 'systemd' || ! $process->exists || ! DatabaseServer::query()->where('process_id', $process->id)->exists())
            && in_array($input['desired'] ?? null, ['running', 'stopped'], true);
    }

    /**
     * @param  array<string,mixed>  $input
     * @return array<string,array<string,mixed>>
     */
    private function createSteps(Process $process, array $input): array
    {
        if (! self::engineCreate($process, $input)) {
            return [];
        }
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        $running = $input['desired'] === 'running';
        $docker = $input['runtime'] === 'docker';
        $managed = ($process->runtime_config['environment'] ?? []) !== [];
        [$actions, $features] = $docker
            ? [self::ContainerActions, self::ContainerFeatures]
            : [[...self::CreateActions, ...($managed ? [self::EnvironmentAction] : [])], [...self::CreateFeatures, ...($running ? [UnitStability::Feature] : [])]];
        // A managed systemd environment is sealed to the Node's recipient key; a container's travels in the create order's box.
        $recipient = RustMetricsEnableAdmission::recipient($node);
        if ($node->platform !== 'linux' || $node->status !== LifecycleStatus::Active || ($managed && $recipient === null)
            || ! $this->receipts->available('process.create', $node->id, $actions, $features, owned: true)) {
            throw new ResourceOperationException('process.executor_unavailable', "Node [{$node->name}] cannot run the Process create on its executor.", 409);
        }
        $target = $this->targets->forInstallation($process);
        $material = ValidatedData::object($this->secrets->materialFor($process, $target, $input)->value);
        $name = ValidatedData::string($input['name']);
        if ($docker) {
            return self::createContainer($name, $process->id, ValidatedData::string($input['spec']), ValidatedData::object($material['definition']), $running, $managed);
        }
        $environment = ValidatedData::string($material['environment']);
        $sealed = $environment === '# Orbit Process '.$process->id."\n" || $recipient === null ? null :
            self::sealEnvironment(ValidatedData::string($material['environment_path']), $environment, $recipient);
        $mounts = array_values(array_map(ValidatedData::string(...), (array) ($input['required_mount_paths'] ?? [])));

        return self::create($name, $process->id, ValidatedData::string($material['content']), $running, $mounts, $target->user, $sealed);
    }

    /**
     * Whether a start, stop or restart runs on the executor: a Node's own systemd unit or Docker container with no container
     * placement, Vite plan, preset, Project definition, release layout, production release or on-demand start, and not the
     * Node's host Horizon unit, whose stop waits for its drain. Instance-owned Processes, dev servers, production and Horizon
     * keep the Gateway engine or Swamp until their slices move.
     *
     * @param  array<string,mixed>  $input
     */
    public static function engineControl(Process $process, array $input): bool
    {
        $runtime = $input['runtime'] ?? null;

        return $process->owner_type === Node::class && $process->owner_id === ($input['node_id'] ?? null)
            && in_array($runtime, ['systemd', 'docker'], true) && ($input['variant'] ?? $runtime) === $runtime
            && $process->runtime->value === $runtime && ($runtime === 'systemd' || is_string($input['image'] ?? null))
            && ! isset($input['container']) && ! isset($input['vite_plan']) && ($input['vite'] ?? null) === null
            && ! isset($input['directory']) && ! isset($input['production_control'])
            && ! isset($process->runtime_config['preset']) && ! $process->isDevServerPreset() && $process->source_definition_id === null
            && ($input['on_demand'] ?? null) === false
            && ($runtime === 'docker' || ! GatewayHorizon::runs($process));
    }

    /**
     * @param  array<string,mixed>  $input
     * @return array<string,array<string,mixed>>
     */
    private function controlSteps(string $kind, Process $process, array $input): array
    {
        if (! self::engineControl($process, $input)) {
            return [];
        }
        // Plain Node restarts change the run only. Existing Node Service and custom proxy attachments keep their endpoint.
        $restart = $kind === 'process.restart';
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        if ($node->placementEnvironment() !== 'development' || ! $node->roles->contains('role', RoleName::AppDev)) {
            return [];
        }
        $unit = $input['runtime'] === 'systemd';
        [$actions, $features] = match (true) {
            $restart && $unit => [[ProcessControlEngineFlow::UnitReadAction, ProcessControlEngineFlow::UnitRestartAction],
                [...ProcessControlEngineFlow::UnitReadFeatures, ...ProcessControlEngineFlow::UnitRestartFeatures]],
            $restart => [[ProcessControlEngineFlow::ContainerReadAction, ProcessControlEngineFlow::ContainerRestartAction],
                [...self::ContainerControlReadFeatures, ...self::ContainerRestartFeatures]],
            $unit => [[ProcessControlEngineFlow::UnitAction], ProcessControlEngineFlow::UnitFeatures],
            default => [[ProcessControlEngineFlow::ContainerReadAction, ProcessControlEngineFlow::ContainerAction],
                [...self::ContainerControlReadFeatures, ...self::ContainerConvergeFeatures]],
        };
        if ($node->platform !== 'linux' || $node->status !== LifecycleStatus::Active
            || ! $this->receipts->available($kind, $node->id, $actions, $features, owned: true)) {
            throw new ResourceOperationException('process.executor_unavailable', "Node [{$node->name}] cannot run the Process control on its executor.", 409);
        }

        $name = ValidatedData::string($input['name']);

        return $unit ? self::unitControl($kind, $name) : self::containerControl($kind, $name, $process->id);
    }

    /** @return array<string,array<string,mixed>> */
    private static function unitControl(string $kind, string $unit): array
    {
        if ($kind !== 'process.restart') {
            $running = $kind === 'process.start';

            return ['converge' => ['action' => ProcessControlEngineFlow::UnitAction, 'input' => [
                'unit' => $unit, 'enabled' => $running, 'state' => $running ? 'running' : 'stopped', 'budget_ms' => self::Budget,
                'strict' => true, ...($running ? [] : ['final_stop' => true]),
            ]]];
        }

        return [
            'read' => ['action' => ProcessControlEngineFlow::UnitReadAction, 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'replay' => 'first',
            ], 'receipt_expect' => (object) []],
            'restart' => ['action' => ProcessControlEngineFlow::UnitRestartAction, 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'parity' => true, 'enabled' => true, 'call_ms' => 60_000, 'polls' => 30, 'poll_ms' => 1_000,
            ], 'input_from' => ['step' => 'read', 'field' => 'invocation_id', 'target' => 'expect_invocation'], 'receipt_expect' => (object) []],
        ];
    }

    /**
     * Read the named container's ownership label and pin its ID. Journal that first receipt so a resend cannot pick up
     * a replacement. Start, stop and restart act on the checked container, whose configured image may be a tag or digest.
     *
     * @return array<string,array<string,mixed>>
     */
    private static function containerControl(string $kind, string $name, int $processId): array
    {
        $owner = ['orbit.process.id' => (string) $processId];
        $order = ['parity' => true, 'name' => $name, 'timeout_seconds' => 20];
        $steps = ['read' => ['action' => ProcessControlEngineFlow::ContainerReadAction, 'input' => [
            'name' => $name, 'timeout_seconds' => 20, 'replay' => 'first', 'labels' => array_keys($owner),
        ], 'receipt_expect' => ['labels' => $owner]]];
        if ($kind === 'process.restart') {
            $steps['restart'] = ['action' => ProcessControlEngineFlow::ContainerRestartAction, 'input' => [
                ...$order, 'restart_seconds' => 60,
            ], 'input_from' => [['step' => 'read', 'field' => 'id', 'target' => 'expect.id'],
                ['step' => 'read', 'field' => 'started_at', 'target' => 'expect.started_at']], 'receipt_expect' => (object) []];
        } else {
            $steps['converge'] = ['action' => ProcessControlEngineFlow::ContainerAction, 'input' => [
                ...$order, 'state' => $kind === 'process.start' ? 'running' : 'stopped',
            ], 'input_from' => ['step' => 'read', 'field' => 'id', 'target' => 'expected_id']];
        }

        return $steps;
    }

    /**
     * The sealed write of a managed environment file, at the path the unit's `EnvironmentFile=` names.
     *
     * @return array<string,mixed>
     */
    private static function sealEnvironment(string $path, #[SensitiveParameter] string $environment, string $recipient): array
    {
        try {
            $sealed = base64_encode(sodium_crypto_box_seal($environment, $recipient));
        } catch (SodiumException) {
            throw new ResourceOperationException('process.executor_unavailable', 'The Process environment could not be sealed to its Node.', 409);
        }

        return ['path' => $path, 'recipient_path' => self::RecipientPath,
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'], 'sealed' => $sealed, 'sha256' => hash('sha256', $environment)];
    }

    /**
     * The create plan of one Node-owned Process container. The image is pulled by its tag or digest and the container is made
     * from the repository digest the pull answers. The container carries Orbit's labels; any other container at its name
     * fails `docker.container_exists` and stays untouched. Its environment travels only in the create order's sealed box. A
     * started container must keep its run across two reads 10 s apart; a stopped one is stopped and must read `exited`.
     *
     * @param  array<string,mixed>  $definition  DockerProcessRenderer::containerInput, without its environment
     * @return array<string,array<string,mixed>>
     */
    public static function createContainer(string $name, int $id, string $spec, array $definition, bool $running, bool $environment): array
    {
        // Both writes answer JSON rather than a change count: an empty receipt expectation takes that answer as the step's output.
        $plan = ['pull-image' => ['action' => 'docker.image.pull', 'input' => [
            'image' => ValidatedData::string($definition['image']), 'timeout_seconds' => self::PullSeconds,
        ], 'receipt_expect' => (object) []]];
        $create = [
            'name' => $name,
            'command' => array_values(array_map(ValidatedData::string(...), (array) $definition['command'])),
            'restart' => ValidatedData::string($definition['restart']),
            'ports' => array_values(array_map(ValidatedData::string(...), (array) ($definition['ports'] ?? []))),
            'mounts' => array_values((array) ($definition['mounts'] ?? [])),
            'labels' => ['orbit.managed' => 'true', 'orbit.container.kind' => 'process', 'orbit.process.id' => (string) $id, 'orbit.process.spec' => $spec],
            'timeout_seconds' => self::DockerSeconds,
        ];
        if (is_string($definition['working_directory'] ?? null)) {
            $create['working_directory'] = $definition['working_directory'];
        }
        $plan['create-container'] = ['action' => 'docker.container.process.create', 'input' => $create, 'receipt_expect' => (object) [],
            'input_from' => ['step' => 'pull-image', 'field' => 'reference', 'target' => 'image'],
            ...($environment ? ['seal_environment' => true] : [])];
        $read = ['action' => 'docker.container.read', 'input' => ['name' => $name, 'timeout_seconds' => self::DockerSeconds]];
        if ($running) {
            // Both reads must find the run the create started: the same `started_at` as its answer, so a restart fails them.
            $plan['first-container-read'] = [...$read, 'expect' => ['status' => 'running'], 'capture' => true,
                'expect_from' => ['step' => 'create-container', 'field' => 'started_at']];
            $plan['second-container-read'] = [...$read, 'expect' => ['status' => 'running'], 'delay_after' => 'first-container-read',
                'delay_ms' => UnitStability::DelayMs, 'expect_from' => ['step' => 'create-container', 'field' => 'started_at']];
        } else {
            $plan['stop-container'] = ['action' => 'docker.container.ensure', 'input' => [
                'name' => $name, 'state' => 'stopped', 'timeout_seconds' => self::DockerSeconds,
            ], 'input_from' => ['step' => 'create-container', 'field' => 'id', 'target' => 'expected_id']];
            $plan['verify-container'] = [...$read, 'expect' => ['status' => 'exited']];
        }

        return $plan;
    }

    /**
     * The create plan of one Node-owned systemd unit. The unit file is published only when it is missing or already holds this
     * Process's own `X-Orbit-Process-ID` line; any other file there fails `file.owner_mismatch` and nothing changes. A started
     * unit must stay up across the two stability reads.
     *
     * A managed environment file is written first, sealed, into the Process's own root-only folder; when the create fails, the
     * folder is removed only if this create made it.
     *
     * @param  list<string>  $mounts
     * @param  array<string,mixed>|null  $environment  the `file.sealed.ensure` input of a managed environment
     * @return array<string,array<string,mixed>>
     */
    public static function create(string $unit, int $id, string $unitBytes, bool $running, array $mounts, string $user, ?array $environment = null): array
    {
        $marker = self::marker($id);
        $plan = ['check-account' => ['action' => 'account.read', 'input' => ['user' => $user], 'expect' => ['state' => 'present']]];
        // The mounts the unit requires must be there before it starts; a stopped unit does not need them yet.
        if ($running) {
            foreach ($mounts === [] ? ['/'] : $mounts as $index => $mount) {
                $plan['check-mount'.($index === 0 ? '' : '-'.$index)] = self::readFile($mount, ['state' => 'present', 'type' => 'directory']);
            }
        }
        if ($environment !== null) {
            $folder = '/etc/orbit/processes/'.$id;
            // The read before decides the cleanup: only a folder this create made (absent before) is removed on failure.
            $plan['read-environment-folder'] = ['action' => 'file.read', 'input' => ['path' => $folder], 'observe' => true];
            $plan['ensure-environment-folder'] = ['action' => 'file.ensure', 'input' => [
                'path' => $folder, 'state' => 'directory', 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0700'],
            ]];
            $plan['write-environment'] = ['action' => self::EnvironmentAction, 'input' => $environment];
            $plan['remove-environment-folder'] = [...self::absent($folder, recursive: true), 'cleanup_only' => true,
                'cleanup_after' => 'ensure-environment-folder', 'when' => ['step' => 'read-environment-folder', 'expect' => ['state' => 'absent']]];
        }
        $plan['publish-unit'] = ['action' => 'file.ensure', 'input' => [
            'path' => '/etc/systemd/system/'.$unit, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($unitBytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'], 'owner_line' => 'X-Orbit-Process-ID='.$id,
        ]];
        $plan['load-unit-file'] = [...self::manager($unit, $marker), 'when' => ['step' => 'publish-unit', 'changed' => true]];
        $policy = ['unit' => $unit, 'enabled' => $running, 'state' => $running ? 'running' : 'stopped', 'budget_ms' => self::Budget, 'strict' => true];
        $plan['apply-unit'] = ['action' => 'systemd.unit.ensure', 'input' => $policy];
        $plan['activate-unit-file'] = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]];
        $read = ['unit' => $unit, 'budget_ms' => self::Budget];
        if ($running) {
            $plan['first-stability-read'] = UnitStability::first($read);
            $plan['second-stability-read'] = UnitStability::second('first-stability-read', $read);
        } else {
            $plan['final-stop'] = ['action' => 'systemd.unit.ensure', 'input' => [...$policy, 'final_stop' => true]];
        }
        $plan['verify-unit'] = ['action' => 'systemd.unit.read', 'input' => $read, 'expect' => [
            'load_state' => 'loaded', 'active_state' => $running ? 'active' : 'inactive', 'unit_file_state' => $running ? 'enabled' : 'disabled',
        ]];
        $plan['clear-reload-marker'] = self::absent($marker);

        return $plan;
    }

    /** @return array<string,array<string,mixed>> */
    public static function install(string $kind, string $unit, int $id, string $unitBytes): array
    {
        $updating = $kind === 'process.update';
        $member = $kind === RustProcessInstallMember::Kind;
        if (! $updating && ! $member) {
            throw new LogicException('A signed Process installation kind is required.');
        }
        $path = '/etc/systemd/system/'.$unit;
        $marker = self::marker($id);
        $plan = ['check-mount' => self::readFile('/', ['state' => 'present', 'type' => 'directory'])];
        $plan['publish-unit'] = ['action' => 'file.ensure', 'input' => [
            'path' => $path, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($unitBytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
        ]];
        $plan['load-unit-file'] = [...self::manager($unit, $marker), 'when' => ['step' => 'publish-unit', 'changed' => true]];
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget]];
        if ($updating) {
            $plan['pin-invocation'] = [...$read, 'expect' => ['load_state' => 'loaded'], 'capture' => true];
        }
        $policy = ['unit' => $unit, 'enabled' => $updating, 'state' => 'running', 'budget_ms' => self::Budget, 'strict' => true];
        $plan['apply-unit'] = ['action' => 'systemd.unit.ensure', 'input' => $policy];
        if (! $member) {
            $plan['activate-unit-file'] = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]];
        }
        if ($updating) {
            $plan['restart-pinned-run'] = ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'enabled' => true, 'budget_ms' => self::Budget, 'try_restart' => true,
            ], 'input_from' => ['step' => 'pin-invocation', 'field' => 'invocation_id', 'target' => 'from_invocation']];
        }
        $plan['verify-unit'] = [...$read, 'expect' => [
            'load_state' => 'loaded', 'active_state' => 'active', 'unit_file_state' => $updating ? 'enabled' : 'disabled',
        ]];
        $plan['clear-reload-marker'] = self::absent($marker);

        return $plan;
    }

    /** @return array<string,array<string,mixed>> */
    private static function destroy(string $unit, int $id): array
    {
        $path = '/etc/systemd/system/'.$unit;
        $marker = self::marker($id);
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget, 'runtime' => true]];
        $unloaded = ['load_state' => 'not-found', 'unit_file_state' => '', 'main_pid' => 0, 'control_pid' => 0, 'control_group' => '', 'job' => ''];
        $clean = ['active_state' => ['inactive', 'unknown'], 'sub_state' => ['dead', 'unknown']];

        return [
            'stop-unit' => ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'strict' => true, 'enabled' => false, 'state' => 'stopped', 'final_stop' => true,
            ]],
            'remove-unit' => self::absent($path),
            'remove-environment' => self::absent('/etc/orbit/processes/'.$id, recursive: true),
            'reload-manager' => self::manager($unit, $marker),
            'read-unloaded-unit' => [...$read, 'expect' => $unloaded, 'capture' => true],
            'verify-unit-path' => self::readFile($path, ['state' => 'absent']),
            'verify-boot-link' => self::readFile('/etc/systemd/system/multi-user.target.wants/'.$unit, ['state' => 'absent']),
            'clear-failed-cache' => ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'strict' => true, 'enabled' => false, 'reset_failed' => true,
            ], 'when' => ['step' => 'read-unloaded-unit', 'expect' => ['active_state' => 'failed', 'sub_state' => 'failed']]],
            'verify-unloaded-unit' => [...$read, 'expect' => $unloaded, 'expect_one_of' => $clean],
            'clear-reload-marker' => self::absent($marker),
        ];
    }

    private static function marker(int $id): string
    {
        return '/run/orbit-process-reload-'.$id;
    }

    /** @return array<string,mixed> */
    private static function manager(string $unit, string $marker): array
    {
        return ['action' => 'systemd.manager.ensure', 'input' => [
            'reloaded' => true, 'budget_ms' => self::Budget,
            'files' => ['nonce' => bin2hex(random_bytes(16)), 'marker' => $marker, 'units' => [$unit]],
        ]];
    }

    /** @return array<string,mixed> */
    private static function absent(string $path, bool $recursive = false): array
    {
        return ['action' => 'file.ensure', 'input' => ['path' => $path, 'state' => 'absent', ...($recursive ? ['recursive' => true] : [])]];
    }

    /** @param array<string,mixed> $expect
     * @return array<string,mixed>
     */
    private static function readFile(string $path, array $expect): array
    {
        return ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => $expect];
    }

    /** @return array<string,mixed> */
    public static function outcome(Operation $operation): array
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? null);
        $outcome = ValidatedData::object($engine['receipt_outcome']);
        $status = ValidatedData::string($outcome['status']);
        $failed = $status === 'failed';
        $timedOut = ($outcome['timed_out'] ?? false) === true;
        $failedStep = $failed ? ValidatedData::string($outcome['failed_step']) : null;
        if (in_array($operation->kind, self::ControlKinds, true)) {
            return self::controlOutcome($operation, $engine, $status, $timedOut, $failedStep);
        }
        // A unit file or container that is not this Process's own: the publish or the create refused to replace it.
        $code = $failedStep === null ? null : OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $failedStep)->value('error_code');
        $foreign = match ([$failedStep, $code]) {
            ['publish-unit', 'file.owner_mismatch'] => 'process.unit_foreign',
            ['create-container', 'docker.container_exists'] => 'process.container_foreign',
            default => null,
        };

        return [
            ...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status,
            'error_code' => $timedOut ? 'operation.timed_out' : ($foreign ?? ($failed ? 'operation.native_failed' : null)),
            ...($failed && ! $timedOut ? ['failure' => [
                'failed_step' => self::stepName(ValidatedData::string($outcome['failed_step'])),
                'stderr_recorded' => false,
            ]] : []),
        ];
    }

    /**
     * A control's end reads as the Gateway engine's did: a failed step is `operation.native_failed` with the process family's
     * step and code (ProcessControlEngineFlow::failure); the primitive's own code stays on the engine step.
     *
     * @param  array<string,mixed>  $engine
     * @return array<string,mixed>
     */
    private static function controlOutcome(Operation $operation, array $engine, string $status, bool $timedOut, ?string $failedStep): array
    {
        $times = (new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms'])))->times();
        if ($failedStep === null || $timedOut) {
            return [...$times, 'status' => $status, 'error_code' => $timedOut ? 'operation.timed_out' : null];
        }
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $failedStep)->firstOrFail(['action', 'error_code']);

        return [...$times, 'status' => $status, 'error_code' => 'operation.native_failed',
            'failure' => ProcessControlEngineFlow::failure($operation, $failedStep, $step->action, (string) $step->error_code)];
    }

    private static function stepName(string $name): string
    {
        if (str_starts_with($name, 'check-mount')) {
            return 'Check required mounts';
        }

        return match ($name) {
            'check-account' => 'Check the account',
            'first-stability-read', 'second-stability-read', 'first-container-read', 'second-container-read' => 'Verify it runs',
            'read-environment-folder', 'ensure-environment-folder', 'write-environment', 'remove-environment-folder' => 'Write the environment',
            'pull-image' => 'Pull the image',
            'create-container' => 'Run the container',
            'stop-container' => 'Stop the container',
            'verify-container' => 'Check the container',
            'publish-unit', 'load-unit-file', 'pin-invocation', 'apply-unit' => 'Apply the unit',
            'activate-unit-file', 'reload-manager', 'clear-reload-marker' => 'Reload systemd',
            'restart-pinned-run' => 'Restart if changed',
            'final-stop', 'stop-unit' => 'Stop the unit',
            'verify-unit', 'verify-unloaded-unit' => 'Check the unit',
            'remove-unit' => 'Remove the unit',
            'remove-environment' => 'Remove the environment',
            'read-unloaded-unit' => 'Read removed unit state',
            'verify-unit-path' => 'Check unit removal',
            'verify-boot-link' => 'Check boot removal',
            'clear-failed-cache' => 'Clear failed unit cache',
            default => throw new LogicException('An admitted Process step is required.'),
        };
    }
}
