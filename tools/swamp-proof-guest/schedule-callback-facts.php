<?php

declare(strict_types=1);

use App\Models\Activity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$node = Node::query()->findOrFail((int) $request['node']);
$result = match ($request['mode']) {
    'access' => ['outgoing' => outgoing($node)],
    'facts' => facts($request, $node),
    'plant' => plant($request, $node),
    default => throw new InvalidArgumentException('Unknown Schedule callback proof mode.'),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

/** @return list<int> */
function outgoing(Node $node): array
{
    return NodeAccess::query()->where('consumer_node_id', $node->id)->orderBy('serving_node_id')->pluck('serving_node_id')
        ->map(static fn (mixed $id): int => (int) $id)->all();
}

/**
 * @param  array<string,mixed>  $request
 * @return array<string,mixed>
 */
function plant(array $request, Node $host): array
{
    $shape = $request['shape'];
    $instance = match ($shape) {
        'container', 'release', 'migration' => Instance::query()->where('node_id', $host->id)->findOrFail((int) $request['instance']),
        default => null,
    };
    if (($shape === 'container' && ! $instance?->runtime()->exists())
        || ($shape === 'release' && ! isset($instance->production_release['live']))
        || ($shape === 'migration' && $instance?->runtime()->exists())) {
        throw new LogicException('The proof Instance is outside its expected placement.');
    }
    $owner = match ($shape) {
        'node', 'install', 'busy' => $host->id,
        'moved' => Node::query()->findOrFail((int) $request['destination'])->id,
        'container', 'release', 'migration' => $instance?->id,
        default => throw new InvalidArgumentException('Unknown historical Schedule fixture shape.'),
    };

    $name = 'proof-schedule-callback-'.bin2hex(random_bytes(4));
    $calendar = '*-*-* *:00/2:10';
    $command = $shape === 'install' ? 'echo fired >> /home/orbit/'.$name.'.fires' : 'true';
    $schedule = Schedule::query()->create([
        'target_type' => $instance === null ? Node::class : Instance::MorphAlias,
        'target_id' => $owner, 'host_node_id' => $host->id, 'name' => $name, 'calendar' => $calendar,
        'command' => $command, 'timeout_seconds' => 15, 'trigger' => 'node',
        'status' => $shape === 'install' ? 'provisioning' : 'active',
        'desired_timer_state' => $request['enabled'] ? 'enabled' : 'disabled',
    ]);

    // Case input: an open Operation record left by an in-flight migration or timer run.
    $open = match ($shape) {
        'migration' => Operation::query()->create([
            'kind' => 'instance.migrate', 'target_type' => 'instance', 'target_id' => $owner,
            'node_id' => $host->id, 'operation_version' => 1, 'status' => 'queued', 'input' => [],
        ]),
        'busy' => Operation::query()->create([
            'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $owner,
            'node_id' => $host->id, 'operation_version' => 1, 'status' => 'queued', 'input' => ['id' => $schedule->id],
        ]),
        default => null,
    };

    $runtime = $shape === 'container' ? $instance?->runtime()->firstOrFail() : null;
    $release = $shape === 'release' ? $instance?->production_release['live'] : null;

    return ['id' => $schedule->id, 'owner' => $owner, 'name' => $name, 'calendar' => $calendar, 'command' => $command,
        'open' => $open?->id, 'container_project' => $runtime?->incus_project ?? ($release === null ? null : 'orbit-releases'),
        'container_name' => $runtime?->container_name ?? ($release === null ? null : 'instance-'.$owner.'-'.substr($release, 0, 12))];
}

/**
 * @param  array<string,mixed>  $request
 * @return array<string,mixed>
 */
function facts(array $request, Node $node): array
{
    $id = $request['schedule'];
    if (! is_string($id) || ! Str::isUuid($id)) {
        throw new InvalidArgumentException('Invalid proof Schedule UUID.');
    }
    $schedule = Schedule::query()->where('name', 'like', 'proof-schedule-callback-%')->findOrFail($id);
    $operations = Operation::query()->where('kind', 'schedule.run')->where('input->id', $schedule->id)->orderBy('id')->get();
    $activity = Activity::query()->where('command', 'schedule:run')->where('caller_node_id', $node->id)
        ->where('properties->path', 'api/v1/schedules/'.$id.'/run')->orderByDesc('id')->first();

    return [
        'name' => $schedule->name,
        'operations' => $operations->map(static fn (Operation $operation): array => [
            'id' => $operation->id, 'status' => $operation->status->value,
            'request_id' => $operation->request_id, 'key' => $operation->idempotency_key,
        ])->all(),
        'activity' => $activity?->only(['request_id', 'status', 'error_code']),
        'outgoing' => outgoing($node),
        'last_run_status' => $schedule->last_run_status?->value,
    ];
}
