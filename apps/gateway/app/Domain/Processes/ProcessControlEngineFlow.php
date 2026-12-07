<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineEvidence;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\StepSpec;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Support\ValidatedData;
use LogicException;

/**
 * `process:start`, `process:stop` and `process:restart` on the state machine (ADR 0271; docs/cli/process/engine/start.mmd, stop.mmd
 * and restart.mmd), for a host systemd unit or a host Docker container on the Process's Node. A unit's start or stop is one
 * desired-state step on the catalogue primitive `systemd.unit.ensure` in its strict form (a loaded unit, exact states, a code
 * per phase, and a stop's final plain stop), with the unit name, boot policy and budget the Gateway sends. A container's start
 * or stop is one desired-state step on `docker.container.ensure` in its parity form (one read, the change only when the status
 * differs, a read-back of status and image), with the container name, image and request limit the Gateway sends. A restart is
 * not a desired state, so it is two: a read (`systemd.unit.read`, `docker.container.read`) pins the run it replaces and, with
 * `replay: first`, answers that first read to every send, and the restart primitive in its parity form (`systemd.unit.restart`,
 * `docker.container.restart`) carries that run in its order, acts only while the Process still runs it, and journals its note
 * before it calls the runtime, so a lost receipt or a resend never restarts twice. The end records through the Process's own projection, as a Swamp run's end did.
 *
 * A Node that does not report a step's action, or its input (for a unit `systemd.unit.strict` and `systemd.unit.strict_parity`,
 * or `systemd.unit.read_replay` and `systemd.unit.restart_parity` for a restart; for a container `docker.container.parity`, or
 * `docker.container.read_replay` and `docker.container.restart_parity` for a restart), keeps the whole Operation on Swamp
 * (EngineKinds::routes).
 *
 * Eligibility comes from the Process and its placement, for both verbs, so one Process never splits its lifecycle across
 * engines. These stay on Swamp (EngineUnsupported): a dev-server Process (`vp-dev`, `vite`: dev route, listener, awake marker),
 * a Process of an Instance outside app-dev (a production release layout), any Process in a container (an Instance container's
 * app-account move is a script; a Gateway release container drains), and a Node's host systemd Horizon Process, whose stop
 * waits for its drain.
 *
 * Production stays on Swamp too, whatever the Node's executor reports: the engine takes a Process only on a Node the Gateway's
 * own roles place in development (Node::placementEnvironment), so an app-prod Node, a Node with both app roles or neither,
 * and a missing Node keep the whole Operation on Swamp, as does an intent with a production release (`production_control`).
 * A Node's own Process also needs the app-dev role: a CI-only Node places its proof copies in development, not its host work.
 */
final readonly class ProcessControlEngineFlow implements EngineDefinition, EngineEvidence
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        'process.start' => self::class,
        'process.stop' => self::class,
        'process.restart' => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        'systemd.unit.ensure' => 'applied',
        'docker.container.ensure' => 'applied',
        // A Process restart's unit and container reads answer the run they pin, and its restarts how they restarted, as output.
        self::UnitReadAction => 'output',
        self::ContainerReadAction => 'output',
        self::UnitRestartAction => 'output',
        self::ContainerRestartAction => 'output',
    ];

    /** @var list<string> */
    public const array Kinds = ['process.start', 'process.stop', 'process.restart'];

    public const string UnitAction = 'systemd.unit.ensure';

    /** The strict input of systemd.unit.ensure: loaded unit, exact states, phase codes and the final stop. */
    public const string StrictFeature = 'systemd.unit.strict';

    /**
     * Strict mode converging as the process family did (ORB-6436): a blocking start or stop, each call bounded by `budget_ms`
     * as the base's `timeout 20`, the final-stop job, and its read-back properties. An executor without it goes to Swamp.
     */
    public const string ParityFeature = 'systemd.unit.strict_parity';

    /**
     * The inputs a Node's executor must report before a unit's start or stop runs on systemd.unit.ensure.
     *
     * @var list<string>
     */
    public const array UnitFeatures = [self::StrictFeature, self::ParityFeature];

    /**
     * The process family's code each strict unit code stands for. The public detail names the action and code a base run
     * records, so a unit step reads exactly as `process.ensure_state` did; the primitive's own code stays on the engine step.
     * The same phase has the same code in the read and restart primitives, so one map serves every step.
     */
    private const array BaseCodes = ['host.input_invalid' => 'process.input_invalid', 'unit.missing' => 'process.unit_missing',
        'unit.apply_failed' => 'process.apply_failed', 'unit.stop_failed' => 'process.unit_stop_failed', 'unit.read_failed' => 'process.read_failed',
        'unit.state_mismatch' => 'process.state_mismatch', 'unit.boot_failed' => 'process.boot_failed',
        'unit.restart_unverified' => 'process.restart_unverified', 'unit.restart_unresolved' => 'process.restart_unresolved',
        'docker.input_invalid' => 'process.input_invalid', 'docker.container_missing' => 'process.container_missing',
        'docker.api_failed' => 'process.apply_failed', 'docker.record_failed' => 'process.apply_failed',
        'docker.readback_failed' => 'process.read_failed', 'docker.readback_mismatch' => 'process.state_mismatch',
        'docker.image_mismatch' => 'process.state_mismatch', 'docker.container_id_mismatch' => 'process.state_mismatch',
        'docker.restart_unverified' => 'process.restart_unverified',
        'docker.restart_unresolved' => 'process.restart_unresolved'];

    /**
     * The process family's action each primitive's step stands for in the public detail: a start or stop for
     * `process.ensure_state`, a restart's read for `process.read_instance` and its restart for `process.restart`.
     */
    private const array BaseActions = [self::UnitAction => self::EnsureDetail, self::ContainerAction => self::EnsureDetail,
        self::UnitReadAction => self::ReadDetail, self::ContainerReadAction => self::ReadDetail,
        self::UnitRestartAction => self::RestartDetail, self::ContainerRestartAction => self::RestartDetail];

    /** The deleted process family's action names, which the public detail of a failed step still reads as. */
    private const string EnsureDetail = 'process.ensure_state';

    private const string ReadDetail = 'process.read_instance';

    private const string RestartDetail = 'process.restart';

    /**
     * The process family's actions, deleted with ADR 0271 row 5 (Engine::retire): a step an Operation bound to one before that
     * release fails with a code that action gave, so its public failure reads as main's for the same phase. A read failed by
     * runtime: a unit's `systemctl show` as `process.read_failed`, a container's inspect as `process.container_missing`.
     *
     * @var array<string, string|array<string, array<string, string>>>
     */
    public const array RetiredActions = [self::EnsureDetail => 'process.apply_failed',
        self::ReadDetail => ['runtime' => ['systemd' => 'process.read_failed', 'docker' => 'process.container_missing']],
        self::RestartDetail => 'process.apply_failed'];

    public const string ContainerAction = 'docker.container.ensure';

    /**
     * The parity input of docker.container.ensure (ORB-6457): the container branch of `process.ensure_state` for a start or a
     * stop, with its image read-back and a code per phase. An executor without it goes to Swamp.
     *
     * @var list<string>
     */
    public const array ContainerFeatures = ['docker.container.parity'];

    /** A restart's read of a unit: its load state and its run's InvocationID, read only. */
    public const string UnitReadAction = 'systemd.unit.read';

    /**
     * The `replay: first` input of systemd.unit.read (ORB-6483): the executor journals the read's first answer, success or
     * failure, and answers it again to every send of the order, as the journaled `process.read_instance` did. A lost read
     * receipt then never pins a run that started after it. An executor without it goes to Swamp.
     *
     * @var list<string>
     */
    public const array UnitReadFeatures = ['systemd.unit.read_replay'];

    public const string UnitRestartAction = 'systemd.unit.restart';

    /**
     * The parity input of systemd.unit.restart (ORB-6474): the unit branch of `process.restart`, its boot policy first, the
     * pinned compare, the journaled note, the blocking restart, the settle and a code per phase. An executor without it goes to Swamp.
     *
     * @var list<string>
     */
    public const array UnitRestartFeatures = ['systemd.unit.restart_parity'];

    /** A restart's read of a container: its run, status and image by its exact name, read only. */
    public const string ContainerReadAction = 'docker.container.read';

    /** The `replay: first` input of docker.container.read (ORB-6483), as for a unit's read. */
    public const array ContainerReadFeatures = ['docker.container.read_replay'];

    public const string ContainerRestartAction = 'docker.container.restart';

    /**
     * The parity input of docker.container.restart (ORB-6476): the container branch of `process.restart`, with its image
     * read-back, the expected run, the settle and a code per phase. An executor without it goes to Swamp.
     *
     * @var list<string>
     */
    public const array ContainerRestartFeatures = ['docker.container.restart_parity'];

    /** Each systemctl call's limit, which parity strict mode applies per call: the base's `timeout 20`. */
    private const int CallMs = 20_000;

    /** Each Docker request's limit in a parity order: the base's `timeout 20` on each docker command. */
    private const int RequestSeconds = 20;

    /** The restart call's own limit: the base's `systemctl restart` and `docker container restart` under `timeout 60`. */
    private const int RestartMs = 60_000;

    /** The base restart's settle: up to 30 reads, 1 s apart. */
    private const int SettlePolls = 30;

    private const int SettlePollMs = 1_000;

    private const string Step = 'converge';

    private const string ReadStep = 'read';

    private const string RestartStep = 'restart';

    public function __construct(private ProcessControlProjection $projection) {}

    public function steps(Operation $operation): array
    {
        $node = self::admitted($operation);

        // The target is the Node's part for this Process: two orders for one Process run one after the other.
        $target = "{$node}:process-{$operation->target_id}";
        if ($operation->kind === 'process.restart') {
            [$read, $readFeatures, $restart, $features] = self::unit($operation)
                ? [self::UnitReadAction, self::UnitReadFeatures, self::UnitRestartAction, self::UnitRestartFeatures]
                : [self::ContainerReadAction, self::ContainerReadFeatures, self::ContainerRestartAction, self::ContainerRestartFeatures];

            return [new StepSpec(self::ReadStep, $node, $read, $target, budgetMs: 60_000, resendMs: 15_000, features: $readFeatures),
                new StepSpec(self::RestartStep, $node, $restart, $target, after: [self::ReadStep], budgetMs: 120_000, resendMs: 15_000, features: $features)];
        }

        return [self::unit($operation) ? new StepSpec(self::Step, $node, self::UnitAction, $target, budgetMs: 120_000, resendMs: 15_000, features: self::UnitFeatures)
            : new StepSpec(self::Step, $node, self::ContainerAction, $target, budgetMs: 120_000, resendMs: 15_000, features: self::ContainerFeatures)];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $restart = $operation->kind === 'process.restart';
        if (! in_array($step, $restart ? [self::ReadStep, self::RestartStep] : [self::Step], true)) {
            throw new LogicException("Unknown Process step [{$step}].");
        }
        self::admitted($operation);
        $input = $operation->input;
        $running = $operation->kind !== 'process.stop';
        // As Swamp's `Set boot policy`: enabled at boot only while running and not on demand.
        $enabled = $running && $input['on_demand'] !== true;
        // The input follows the primitive the step was bound with.
        $action = ($run->steps[$step] ?? throw new LogicException("The Process step [{$step}] is not bound."))->action;
        if ($action === self::UnitAction) {
            // A stop ends with Swamp's plain `Stop the unit`, on every run.
            $unit = ['unit' => ValidatedData::string($input['name']), 'enabled' => $enabled, 'budget_ms' => self::CallMs, 'strict' => true];

            return $running ? [...$unit, 'state' => 'running'] : [...$unit, 'state' => 'stopped', 'final_stop' => true];
        }
        if ($action === self::ContainerAction) {
            return ['parity' => true, 'name' => ValidatedData::string($input['name']), 'state' => $running ? 'running' : 'stopped',
                'image' => ValidatedData::string($input['image']), 'timeout_seconds' => self::RequestSeconds];
        }
        // A read answers its first execution to every send, so a resend pins the run the first send read.
        if ($action === self::UnitReadAction) {
            return ['unit' => ValidatedData::string($input['name']), 'budget_ms' => self::CallMs, 'replay' => 'first'];
        }
        if ($action === self::ContainerReadAction) {
            return ['name' => ValidatedData::string($input['name']), 'timeout_seconds' => self::RequestSeconds, 'replay' => 'first'];
        }
        // A restart's order carries the run its read answered; every send of the step reads the same recorded output.
        $pinned = fn (): array => self::answer((string) $run->output(self::ReadStep));
        if ($action === self::UnitRestartAction) {
            return ['unit' => ValidatedData::string($input['name']), 'budget_ms' => self::CallMs, 'parity' => true, 'enabled' => $enabled,
                'expect_invocation' => ValidatedData::string($pinned()['invocation_id'] ?? null), 'call_ms' => self::RestartMs,
                'polls' => self::SettlePolls, 'poll_ms' => self::SettlePollMs];
        }
        if ($action === self::ContainerRestartAction) {
            $read = $pinned();

            return ['parity' => true, 'name' => ValidatedData::string($input['name']), 'image' => ValidatedData::string($input['image']),
                'expect' => ['id' => ValidatedData::string($read['id'] ?? null), 'started_at' => ValidatedData::string($read['started_at'] ?? null)],
                'timeout_seconds' => self::RequestSeconds, 'restart_seconds' => intdiv(self::RestartMs, 1000)];
        }

        // A step bound to a deleted action fails at Engine::retire before any order is signed.
        throw new LogicException("The Process step [{$step}] is bound to [{$action}], which no primitive answers.");
    }

    /**
     * A restart's steps answer the evidence of the action they were bound with, in any member order: a unit read its four
     * states, a container read its run, status and image, and a restart how it restarted and the new run, never an empty one.
     */
    public function evidence(Operation $operation, string $step, string $output): bool
    {
        if (! in_array($step, [self::ReadStep, self::RestartStep], true)) {
            return true;
        }
        $answer = json_decode($output, true);
        if (! is_array($answer) || array_is_list($answer)) {
            return false;
        }
        $keys = array_keys($answer);
        sort($keys);
        $action = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', $step)->value('action');
        [$fields, $run] = match ($action) {
            self::UnitReadAction => [['active_state', 'invocation_id', 'load_state', 'unit_file_state'], []],
            self::ContainerReadAction => [['id', 'image', 'started_at', 'status'], ['id', 'started_at']],
            self::UnitRestartAction => [['invocation_id', 'restarted'], ['invocation_id']],
            self::ContainerRestartAction => [['id', 'restarted', 'started_at'], ['id', 'started_at']],
            default => [null, []],
        };
        $restart = in_array($action, [self::UnitRestartAction, self::ContainerRestartAction], true);

        return $keys === $fields && array_all($answer, fn (mixed $value, string $key): bool => is_string($value))
            && array_all($run, fn (string $key): bool => $answer[$key] !== '')
            && (! $restart || in_array($answer['restarted'], ['now', 'already', 'recovered'], true));
    }

    /**
     * The answer of a restart's read, which its evidence check already accepted.
     *
     * @return array<mixed>
     */
    private static function answer(string $output): array
    {
        $answer = json_decode($output, true);
        if (! is_array($answer)) {
            throw new LogicException('The restart has no read run to pin.');
        }

        return $answer;
    }

    /** Whether the Process is a host systemd unit, whose start and stop compose the strict unit primitive. */
    private static function unit(Operation $operation): bool
    {
        return $operation->input['runtime'] === ProcessRuntime::Systemd->value;
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('The Process flow has no Gateway step.');
    }

    /**
     * The public result is the one Swamp's native checks give for the same input: a failed step is `operation.native_failed`,
     * named by the Swamp step it stands for. The primitive's own code stays on the engine step and in the failure's detail.
     */
    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => 'operation.native_failed',
                'failure' => self::failure($operation, $failed->name, $failed->action, (string) $failed->error_code)],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null],
            default => ['status' => 'cancelled', 'error_code' => null],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    /**
     * The failure a base run records for the same phase: a primitive's step reads as the process family's step it replaces
     * (`process.ensure_state`, `process.read_instance` or `process.restart`), with that family's code, in its failed step and
     * its detail. A retired step already names that action and carries its code.
     *
     * @return array{failed_step: string, detail: string, stderr_recorded: false}
     */
    public static function failure(Operation $operation, string $step, string $action, string $code): array
    {
        if ($step === self::ReadStep && $action === self::ContainerReadAction
            && in_array($operation->kind, ['process.start', 'process.stop'], true)) {
            [$step, $action] = [self::Step, self::ContainerAction];
        }
        if (isset(self::BaseActions[$action])) {
            [$action, $code] = [self::BaseActions[$action], self::BaseCodes[$code] ?? $code];
        }

        return ['failed_step' => self::swampStep($operation, $step, $code), 'detail' => $action.' '.$code, 'stderr_recorded' => false];
    }

    /**
     * The step of operation-process-start, -stop or -control whose failure the primitive's phase stands for: the change, a stop's
     * plain `Stop the unit`, the check that reads the state back, or the assert on what it read. A restart's read stands for
     * the first step Swamp runs on the Process: a unit's `Set boot policy`, a container's restart.
     */
    private static function swampStep(Operation $operation, string $step, string $code): string
    {
        $docker = ($operation->input['runtime'] ?? null) === ProcessRuntime::Docker->value;
        $verb = match ($operation->kind) {
            'process.stop' => 'Stop',
            'process.restart' => 'Restart',
            default => 'Start',
        };

        return match (true) {
            $step === self::ReadStep, $code === 'process.boot_failed' => $docker ? 'Restart the container' : 'Set boot policy',
            in_array($code, ['process.state_mismatch', 'process.restart_unverified'], true) => 'Verify the state',
            $code === 'process.read_failed' => $docker ? 'Check the container' : 'Check the unit',
            $code === 'process.unit_stop_failed' => 'Stop the unit',
            $docker => "{$verb} the container",
            default => "{$verb} the Process",
        };
    }

    /** The Process's Node, once the Process and its placement are a shape the primitive covers. */
    private static function admitted(Operation $operation): int
    {
        $input = $operation->input;
        $node = $operation->node_id ?? 0;
        if (! in_array($operation->kind, self::Kinds, true) || $operation->target_type !== 'process'
            || $operation->target_id < 1 || ($input['process_id'] ?? null) !== $operation->target_id || $node < 1 || ($input['node_id'] ?? null) !== $node
            || ! is_string($input['name'] ?? null) || ! is_bool($input['on_demand'] ?? null)) {
            throw new EngineUnsupported('The Process intent is outside the signed control contract.');
        }
        $runtime = $input['runtime'] ?? null;
        if (! in_array($runtime, [ProcessRuntime::Systemd->value, ProcessRuntime::Docker->value], true)
            || ($runtime === ProcessRuntime::Docker->value && ! is_string($input['image'] ?? null))) {
            throw new EngineUnsupported('The Process runtime is outside the signed control contract.');
        }
        if (isset($input['container']) || isset($input['vite_plan']) || ($input['vite'] ?? null) !== null || isset($input['directory'])
            || isset($input['production_control'])) {
            throw new EngineUnsupported('A container, Vite, release-layout or production-release plan stays on Swamp.');
        }
        $host = Node::query()->find($node);
        if ($host?->placementEnvironment() !== 'development') {
            throw new EngineUnsupported('A Process on a production or unclassified Node stays on Swamp.');
        }
        $process = Process::query()->find($operation->target_id);
        if ($process === null || $process->runtime->value !== $runtime || $process->isDevServerPreset()) {
            throw new EngineUnsupported('A dev-server Process stays on Swamp.');
        }
        if ($runtime === ProcessRuntime::Systemd->value && $process->owner_type === Node::class && GatewayHorizon::runs($process)) {
            // The renderer's own drain condition: a Node's host Horizon unit carries the long-drain stop directives, so its stop
            // waits for the drain; its start stays with it. A Gateway release container is a `container` intent, refused above.
            throw new EngineUnsupported('A drain-waiting Process stays on Swamp.');
        }
        $owned = match (true) {
            Instance::isMorphType($process->owner_type) => Instance::query()->find($process->owner_id)?->placedOnAppDev() === true,
            // A Node's own Process needs the app-dev role itself: the CI-place rule places only proof copies in development.
            default => $process->owner_type === Node::class && (int) $process->owner_id === $node
                && $host->roles->contains('role', RoleName::AppDev),
        };
        if (! $owned) {
            throw new EngineUnsupported('Only a Node Process or an app-dev Instance Process runs on the engine.');
        }

        return $node;
    }
}
