<?php

declare(strict_types=1);

use App\Actions\Projects\UpdateProjectAction;
use App\Actions\Schedules\CreateScheduleAction;
use App\Data\Projects\UpdateProjectData;
use App\Data\Schedules\AddScheduleData;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\ContainerInstanceDestroy;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\NestedFleetInnerVolume;
use App\Domain\Instances\Power\ContainerIdleSweep;
use App\Domain\Instances\Power\NodeFileTimes;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\ScheduleTargetType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Carbon\CarbonImmutable;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Domain\ConnLaunchChild;
use Orbit\Extensions\Conn\Domain\ConnLaunchSettlement;

function proofId(?string $value): int
{
    if ($value === null || ! ctype_digit($value) || (int) $value < 1) {
        throw new RuntimeException('Expected a positive fixture ID.');
    }

    return (int) $value;
}

function proofProject(int $id): Project
{
    $project = Project::query()->findOrFail($id);
    if (! preg_match('/\Aproof-clones-[0-9a-f]{8}\z/', $project->slug)) {
        throw new RuntimeException('The case input requires a disposable proof Project.');
    }

    return $project;
}

function fixtureHttpTime(Instance $instance, ?string $argument): void
{
    if ($argument !== 'absent' && ($argument === null || ! ctype_digit($argument))) {
        throw new RuntimeException('Expected the observed log timestamp or its absence.');
    }
    // Case input: the runner observed this exact NoWeb guest's access log on its owning Node. Keep the real Conn reader.
    $path = RuntimeHibernation::accessLogPath(RuntimeHibernation::key($instance->id));
    $time = $argument === 'absent' ? null : (int) $argument;
    app()->instance(NodeFileTimes::class, new class($instance->node_id, $path, $time) implements NodeFileTimes
    {
        public function __construct(private int $nodeId, private string $path, private ?int $time) {}

        public function read(Node $node, array $paths): ?array
        {
            return $node->id === $this->nodeId && $paths === [$this->path] ? [$this->path => $this->time] : null;
        }
    });
}

function restoreFixtureWake(Instance $instance): array
{
    // Case input: a cancelled launch with its own settled wake, before dispatch. Cleanup is the real Conn worker.
    $launch = DB::transaction(static function () use ($instance): Operation {
        $at = now();
        $caller = 'node:'.$instance->node_id;
        $launch = Operation::query()->create([
            'kind' => OperationKinds::ConnLaunch, 'target_type' => 'conn_profile', 'target_id' => 1,
            'node_id' => $instance->node_id, 'status' => 'running', 'cancel_requested_at' => $at, 'triggered_by' => $caller,
            'input' => ['project_id' => $instance->project_id, 'instance_id' => $instance->id],
            'state' => ['launch_phase' => 'cancelling'],
        ]);
        $key = 'conn-launch:'.$launch->id.':wake:case-input';
        $wake = Operation::query()->create([
            'kind' => 'instance.wake', 'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $instance->node_id,
            'triggered_by' => $caller, 'status' => 'succeeded', 'idempotency_key' => $key, 'input' => [],
            'started_at' => $at->copy()->subSecond(), 'finished_at' => $at, 'state' => ['conn_launch_owner' => $launch->id],
        ]);
        $launch->update(['state' => [...$launch->state,
            'launch_children' => [ConnLaunchChild::Wake->value => ['id' => $wake->id, 'key' => $key, 'owned' => true]]]]);

        return $launch;
    });
    app(ConnLaunchSettlement::class)->advance($launch);

    return ['launch' => $launch->id];
}

function jetstream(string $subject, array $payload): array
{
    $response = app(EngineBus::class)->client()->dispatch($subject, $payload);

    return json_decode((string) $response, true, flags: JSON_THROW_ON_ERROR);
}

function sleepMessage(string $mode, int $node, int $operation, int $target): ?array
{
    $sleep = Operation::query()->findOrFail($operation);
    if ($sleep->kind !== 'instance.sleep' || $sleep->target_id !== $target || $sleep->node_id !== $node) {
        throw new RuntimeException('The selected order is not this fixture sleep.');
    }
    proofProject(Instance::query()->findOrFail($target)->project_id);

    $order = $mode === 'pending-order';
    $stream = $order ? 'ORDERS' : 'RECEIPTS';
    $subject = $order ? "orbit.node.{$node}.orders" : "orbit.receipts.{$node}";
    $reply = jetstream('$JS.API.STREAM.MSG.GET.'.$stream, ['last_by_subj' => $subject]);
    $message = $reply['message'] ?? null;
    if ($message === null) {
        if (isset($reply['error']) && ($reply['error']['code'] ?? null) !== 404) {
            throw new RuntimeException('JetStream refused the fixture message lookup.');
        }

        return null;
    }
    if ($message['subject'] !== $subject) {
        throw new RuntimeException('JetStream returned the wrong subject.');
    }
    $bytes = base64_decode($message['data'], true);
    if ($bytes === false) {
        throw new RuntimeException('The fixture message data is invalid.');
    }
    if ($order) {
        [$payload, $signature] = array_pad(explode('.', $bytes, 2), 2, '');
        $payload = base64_decode($payload, true);
        $signature = base64_decode($signature, true);
        if (! is_string($payload) || ! is_string($signature) || strlen($signature) !== SODIUM_CRYPTO_SIGN_BYTES
            || ! array_any(config('orbit.executor.public_keys'), static fn (string $key): bool =>
                sodium_crypto_sign_verify_detached($signature, $payload, base64_decode($key, true)))) {
            throw new RuntimeException('The proof order is not signed by the configured Gateway.');
        }
        $line = json_decode($payload, true, flags: JSON_THROW_ON_ERROR);
    } else {
        $receipt = json_decode($bytes, true, flags: JSON_THROW_ON_ERROR);
        if (($receipt['node'] ?? null) !== (string) $node) {
            throw new RuntimeException('JetStream returned the wrong receipt Node.');
        }
        $line = $receipt['line'] ?? [];
    }
    if (($line['operation'] ?? null) !== $operation.':sleep' || ($line['action'] ?? null) !== 'sleep'
        || ($line['target'] ?? null) !== (string) $target || ($order && ($line['node'] ?? null) !== (string) $node)) {
        return null;
    }
    $kept = ! $order && ! in_array($line['status'] ?? null, ['done'], true);
    if (! $order && ! $kept && (jetstream('$JS.API.STREAM.MSG.DELETE.RECEIPTS', ['seq' => $message['seq']])['success'] ?? false) !== true) {
        throw new RuntimeException('JetStream did not delete the fixture receipt.');
    }

    return ['sequence' => $message['seq'], 'kept' => $kept, 'line' => array_intersect_key($line,
        array_flip(['operation', 'target', 'action', 'status', 'code', 'expires_ms']))];
}

function sleepCaseInput(string $mode, array $argv): ?array
{
    if ($mode === 'allow-nested-project') {
        $project = proofProject(proofId($argv[2] ?? null));
        // Case input: the operator allow-list entry, scoped to this process. Apply the real Project update action.
        config(['instances.nested_fleet_projects' => [$project->id]]);
        $updated = app(UpdateProjectAction::class)->execute($project, new UpdateProjectData(
            typeProvided: false, type: null, slugProvided: false, slug: null, repositoryUrlProvided: false,
            repositoryUrl: null, defaultBranchProvided: false, defaultBranch: null, rootProvided: false, root: null,
            nestedFleetProvided: true, nestedFleet: true,
        ));

        return ['nested' => $updated->nested_fleet];
    }
    if (in_array($mode, ['pause', 'resume'], true)) {
        $seconds = $mode === 'pause' ? 180 : -5;
        $consumer = match ($argv[2] ?? null) {
            'receipts' => 'RECEIPTS.gateway-receipts',
            'orders' => 'ORDERS.node-'.proofId($argv[3] ?? null),
            default => throw new RuntimeException('Expected receipts or orders.'),
        };
        $data = jetstream('$JS.API.CONSUMER.PAUSE.'.$consumer, ['pause_until' => gmdate(DATE_ATOM, time() + $seconds)]);
        if (isset($data['error']) || ($data['paused'] ?? false) !== ($seconds > 0)) {
            throw new RuntimeException('JetStream did not change fixture consumer delivery.');
        }

        return ['paused' => $seconds > 0];
    }
    if (in_array($mode, ['pending-order', 'drop-receipt'], true)) {
        return sleepMessage($mode, proofId($argv[2] ?? null), proofId($argv[3] ?? null), proofId($argv[4] ?? null));
    }
    $instance = Instance::query()->findOrFail(proofId($argv[2] ?? null));
    $project = proofProject($instance->project_id);
    if ($mode === 'legacy-nested-default') {
        $operation = Operation::query()->findOrFail(proofId($argv[3] ?? null));
        $runtime = $instance->runtime()->firstOrFail();
        if (! $project->nested_fleet || $instance->name !== 'default' || ! ContainerInstanceDestroy::failedDefault($instance)
            || $runtime->incus_project !== InstancePlacement::NestedProject || $runtime->power_state !== InstanceRuntimePowerState::Stopped
            || $runtime->inner_volume !== NestedFleetInnerVolume::name($runtime->container_name)
            || $operation->kind !== 'instance.create' || $operation->status !== OperationStatus::Failed
            || $operation->target_type !== 'instance' || $operation->target_id !== $instance->id || $operation->node_id !== $instance->node_id
            || $operation->error_code !== 'instance.container_container_failed') {
            throw new RuntimeException('The fixture has no failed nested default reservation to use.');
        }
        // Historical case input: this default predates a dedicated inner volume. Provisioning and cloning still run in Orbit.
        $runtime->forceFill(['inner_volume' => null])->saveOrFail();

        return ['instance' => $instance->id];
    }
    if ($mode === 'container-timer') {
        // Case input: select the product's container Schedule admission for this process only.
        config(['orbit.rust_receipt_plans' => [...config('orbit.rust_receipt_plans'), 'schedule.container']]);
        $operation = app(CreateScheduleAction::class)->admit(new AddScheduleData(
            ScheduleTargetType::Instance, $instance->id, 'sleep-proof', '*-*-* 03:00:00', 'true',
        ));

        return ['operation' => $operation->id];
    }
    if ($mode === 'active-task') {
        return DB::transaction(static function () use ($instance): array {
            $task = Task::query()->forceCreate([
                'project_id' => $instance->project_id, 'title' => 'sleep proof stale task',
                'brief' => 'Admission case input.', 'status' => 'running',
            ]);
            // Case input: an older task still names this Instance after its worker stopped.
            DB::table('tasks')->where('id', $task->id)->update([
                'taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id,
            ]);

            return ['task' => $task->id];
        });
    }
    fixtureHttpTime($instance, $argv[3] ?? null);
    if ($mode === 'conn-restore') {
        return restoreFixtureWake($instance);
    }
    if ($mode === 'idle-sweep') {
        $sweep = app(ContainerIdleSweep::class);
        $now = CarbonImmutable::now();
        $watch = $instance->runtime()->firstOrFail()->idle_watch_started_at;
        $first = $sweep->run(false, [$instance->id], 60, $watch === null ? $now : CarbonImmutable::instance($watch))[0];
        if (! in_array($first->reason, ['watch_starting', 'watching'], true)) {
            return ['operation' => null, 'initial_reason' => $first->reason];
        }
        // Case input: advance just the scoped sweep clock. The worker's clock and its signed order deadlines stay real.
        $last = $sweep->run(false, [$instance->id], 60, $now->addSeconds(61))[0];

        return ['operation' => $last->operationId, 'initial_reason' => $first->reason, 'reason' => $last->reason];
    }

    throw new RuntimeException('Unknown sleep fixture action.');
}

try {
    chdir(__DIR__.'/../../apps/gateway');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();
    if (gethostname() !== 'nested-gateway' || GatewayBus::address() !== '10.45.0.1') {
        throw new RuntimeException('The sleep fixture requires the isolated proof Gateway.');
    }
    $data = sleepCaseInput($argv[1] ?? '', $argv);
    echo json_encode(['ok' => true, 'data' => $data], JSON_THROW_ON_ERROR), "\n";
} catch (Throwable $error) {
    // Bootstrap and product exceptions must keep the machine-readable envelope. Do not copy connection text or credentials.
    $reason = $error instanceof ResourceOperationException ? $error->errorCode
        : get_debug_type($error).' at '.basename($error->getFile()).':'.$error->getLine();
    echo json_encode(['ok' => false, 'error' => $reason], JSON_THROW_ON_ERROR), "\n";
    exit(1);
}
