<?php

declare(strict_types=1);

// Labelled historical checkout and Schedule inputs for instance:unregister. All other calls read the resulting records.
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use App\Rules\SupportedPhpVersion;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$result = match ($request['mode']) {
    'checkout' => checkout($request),
    'finish-checkout' => finishCheckout($request),
    'legacy-timer' => legacyTimer($request),
    'move-timer-target' => moveTimerTarget($request),
    'facts' => facts($request),
    default => throw new InvalidArgumentException('unknown instance:unregister proof mode'),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

/** @return array{Instance, string} */
function fixture(array $request): array
{
    $instance = Instance::query()->findOrFail((int) $request['instance']);
    if (preg_match('/\Aproof-env-[a-f0-9]{8}-[a-z]+\z/D', $instance->name) !== 1
        || preg_match('/\Aproof-env-[a-f0-9]+\z/D', $instance->project->slug) !== 1) {
        throw new RuntimeException('the Instance is not an unregister proof checkout');
    }

    return [$instance, '/home/orbit/'.$instance->name];
}

function checkout(array $request): array
{
    [$instance, $path] = fixture($request);
    return ['checkout' => $path, 'repository' => $instance->project->repository_url];
}

function finishCheckout(array $request): array
{
    [$instance, $path] = fixture($request);
    $commit = $request['commit'];
    if (! is_string($commit) || preg_match('/\A[a-f0-9]{40}\z/D', $commit) !== 1) {
        throw new InvalidArgumentException('the historical checkout needs a Git commit');
    }
    $instance->forceFill(['starting_commit' => ($request['commitless'] ?? false) === true ? null : $commit, 'auto_deploy' => true]);
    if (isset($request['php_version'])) {
        if (! SupportedPhpVersion::isSupported($request['php_version'])) {
            throw new InvalidArgumentException('the historical checkout needs a supported PHP version');
        }
        $instance->selected_php_version = $request['php_version'];
    }
    if (isset($request['production_node'])) {
        $node = Node::query()->findOrFail((int) $request['production_node']);
        if ($node->placementEnvironment() !== 'production') {
            throw new InvalidArgumentException('the historical production fixture needs app-prod');
        }
        $instance->node_id = $node->id;
    }
    $instance->save();
    if (($request['records'] ?? false) === true) {
        // Historical SQLite registration and stored environment records. The backing files were part of the checkout.
        DB::table('database_connections')->insert(['slug' => $instance->name, 'driver' => 'sqlite', 'node_id' => $instance->node_id,
            'path' => $path.'/database.sqlite', 'owner_instance_id' => $instance->id]);
        DB::table('instance_environment_values')->insert(['instance_id' => $instance->id, 'env_key' => 'APP_NAME', 'env_value' => 'proof']);
    }

    return ['checkout' => $path];
}

function legacyTimer(array $request): array
{
    $name = $request['name'];
    $node = Node::query()->findOrFail((int) $request['node']);
    if (! is_string($name) || preg_match('/\Aproof-unregister-[a-f0-9]{8}\z/D', $name) !== 1) {
        throw new InvalidArgumentException('the proof timer name is invalid');
    }
    $schedule = Schedule::query()->create(['target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id,
        'name' => $name, 'calendar' => $request['calendar'], 'command' => $request['command'], 'timeout_seconds' => 15,
        'desired_timer_state' => 'enabled', 'trigger' => 'node', 'status' => 'provisioning']);

    return ['id' => $schedule->id];
}

function moveTimerTarget(array $request): array
{
    [$instance] = fixture($request);
    $schedule = Schedule::query()->findOrFail($request['schedule']);
    if (! str_starts_with($schedule->name, 'proof-unregister-') || $schedule->trigger->value !== 'node') {
        throw new RuntimeException('the Schedule is not a historical proof timer');
    }
    $schedule->update(['target_type' => Instance::MorphAlias, 'target_id' => $instance->id]);

    return ['host' => $schedule->host_node_id];
}

function facts(array $request): array
{
    $id = (int) $request['instance'];
    $instance = Instance::query()->find($id);
    $removal = InstanceRemoval::query()->where('requested_instance_id', $id)->where('kind', 'unregister')->latest('created_at')->first();
    $operation = isset($request['operation']) ? Operation::query()->findOrFail((int) $request['operation']) : null;

    return [
        'instance' => $instance?->status->value,
        'processes' => DB::table('processes')->whereIn('owner_type', Instance::morphTypes())->where('owner_id', $id)->count(),
        'schedules' => DB::table('schedules')->whereIn('target_type', Instance::morphTypes())->where('target_id', $id)->count(),
        'sqlite' => DB::table('database_connections')->where('owner_instance_id', $id)->count(),
        'environment' => DB::table('instance_environment_values')->where('instance_id', $id)->count(),
        'removal' => $removal?->id,
        'removal_status' => $removal?->status->value,
        'route_withdrawn' => $removal?->route_withdrawn_at !== null,
        'routes' => $instance?->routes()->orderBy('routes.id')->pluck('routes.id')->all() ?? [],
        'publication_holds' => $operation === null ? null : DB::table('route_publication_holds')->where('operation_id', $operation->id)->count(),
        'complete' => data_get($removal?->unregister_progress, 'complete', []),
        'cron_done' => data_get($removal?->unregister_progress, 'cron_done', []),
        'attempts' => Operation::query()->where('kind', 'instance.unregister')->where('target_id', $id)->count(),
        'operation' => $operation === null ? null : [
            'owner' => data_get($operation->state, 'engine.owner'),
            'status' => $operation->status->value,
            'removal' => $operation->input['removal_id'] ?? null,
            'cleanup_groups' => array_keys($operation->input['unregister_groups'] ?? []),
            'steps' => DB::table('operation_engine_steps')->where('operation_id', $operation->id)->orderBy('id')
                ->get(['node_id', 'action', 'first_sent_ms', 'done_ms'])->map(static fn (object $step): array => [
                    'node' => $step->node_id, 'action' => $step->action,
                    'milliseconds' => $step->first_sent_ms !== null && $step->done_ms !== null ? $step->done_ms - $step->first_sent_ms : null,
                ])->all(),
        ],
    ];
}
