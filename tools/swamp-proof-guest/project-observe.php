<?php

declare(strict_types=1);

use App\Actions\Tasks\CreateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectMaintenanceIntent;
use App\Domain\Projects\ScheduledProjectMaintenance;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Domain\Tasks\TaskStatus;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Setting;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Log\Events\MessageLogged;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

/** The scheduled fire's configured identity and its hourly keys. */
function tickEntry(Project $project, string $hour): array
{
    return ['id' => $project->id,
        'repository' => 'github.com/'.strtolower(substr($project->repositoryUrl(), 19, -4)),
        'default_branch' => $project->default_branch, 'check' => $project->task_check,
        'keys' => ['routine' => $project->id.'-routine-2034-12-25',
            'observe' => $project->id.'-observe-'.$hour, 'detect' => $project->id.'-detect-'.$hour]];
}

function operations(Project $project): Illuminate\Database\Eloquent\Builder
{
    return Operation::query()->where('kind', 'project.observe')->where('target_type', 'project')->where('target_id', $project->id);
}

function tick(Project $project, string $hour, ?int $next, bool $invalidKey): array
{
    $refusals = [];
    Log::listen(static function (MessageLogged $event) use (&$refusals): void {
        if ($event->message === 'Scheduled Project maintenance was refused.') {
            $refusals[] = $event->context;
        }
    });
    $entries = [tickEntry($project, $hour)];
    if ($next !== null) {
        $entries[] = tickEntry(Project::query()->findOrFail($next), $hour);
    }
    $failure = null;
    $body = $entries;
    if ($invalidKey) {
        $body[0]['keys']['observe'] = $project->id.'-detect-'.$hour;
    }
    try {
        app(ScheduledProjectMaintenance::class)->applyScheduled(
            ScheduledProjectMaintenance::Workflow,
            ['id' => 'observe-proof-'.$hour, 'startedAt' => $hour.':40Z', 'status' => 'succeeded'],
            ['tick_json' => json_encode(['projects' => $body], JSON_THROW_ON_ERROR)],
        );
    } catch (ResourceOperationException $error) {
        $failure = ['code' => $error->errorCode, 'status' => $error->status];
    }

    return [
        'id' => operations($project)->where('idempotency_key', 'native-maintenance:'.$entries[0]['keys']['observe'])->value('id'),
        'refusals' => $refusals, 'failure' => $failure, 'terminal' => scheduleState()['terminal'] ?? null,
        'continued' => $next === null ? null : (scheduleState()['admissions'][$next.':routine']['operation_id'] ?? null),
    ];
}

function scheduleState(): array
{
    $record = Setting::query()->where('scope_type', SettingScopeType::Gateway)->where('key', ScheduledProjectMaintenance::StateKey)->first();

    return json_decode($record?->value ?? '{}', true, flags: JSON_THROW_ON_ERROR);
}

function seed(Project $project, string $shape): int
{
    $group = app(CreateTaskGroupAction::class)->execute(new CreateTaskGroupData(
        projectId: $project->id, title: 'Proof observe input '.$shape,
        brief: "**Problem:**\n- A historical maintenance group waits for observe.\n\n**Expected outcome:**\n- Observe checks its current state.\n\n**Guardrails:**\n- This is disposable fixture work.",
        status: TaskGroupStatus::Backlog, tasks: [], deliverables: [
            ['id' => 'project-check', 'type' => 'command', 'description' => 'Pass the existing project check.',
                'command' => 'composer check', 'directory' => '.'],
        ], mode: TaskMode::Manual,
    ));
    $capacity = in_array($shape, ['capacity-pending', 'capacity-resume'], true);
    $url = $capacity ? null : 'https://github.com/orbit--proof/detect-fixture/pull/42';
    if ($shape === 'foreign-pr') {
        $url = 'https://github.com/orbit--proof/another-project/pull/42';
    }
    $maintenance = ['mode' => 'package', 'stage' => 'provision', 'admission_pending' => $capacity,
        'project' => ['projectId' => $project->id, 'repository' => $project->repositoryUrl(), 'defaultBranch' => $project->default_branch,
            'check' => $project->task_check], 'targets' => [], 'source_commit' => str_repeat('a', 40)];
    if ($shape === 'merged-pr') {
        // The published group already finished its work before this observation.
        $group->tasks()->update(['status' => TaskStatus::Completed, 'settled_at' => now()]);
        foreach ([
            'check' => ['outcome' => 'passed'],
            'publish' => ['pull_request_url' => $url],
        ] as $kind => $result) {
            // Records of the labelled historical check and publication of this maintenance group.
            $operation = Operation::query()->create([
                'kind' => 'tasks.'.$kind, 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => null,
                'input' => [], 'result' => $result, 'status' => OperationStatus::Succeeded, 'sequence' => 1,
            ]);
            $maintenance[$kind.'_operation_id'] = $operation->id;
        }
    }
    $group->forceFill([
        'status' => $shape === 'merged-pr' ? TaskGroupStatus::Settling : TaskGroupStatus::Todo,
        'pr_url' => $url, 'watched_pr_url' => $url, 'watched_pr_state' => $url === null ? null : 'open',
        'maintenance' => $maintenance, 'capacity_wait_reason' => $capacity ? 'Labelled prior capacity wait' : null,
    ])->saveQuietly();

    if ($shape === 'too-many') {
        $template = (array) DB::table('tasks')->where('id', $group->id)->first();
        unset($template['id']);
        $duplicates = [];
        for ($number = 100; $number < 228; $number++) {
            $url = "https://github.com/orbit--proof/detect-fixture/pull/{$number}";
            $duplicates[] = [...$template, 'pr_url' => $url, 'watched_pr_url' => $url];
        }
        foreach (array_chunk($duplicates, 8) as $chunk) {
            DB::table('tasks')->insert($chunk);
        }
    }

    $state = scheduleState();
    $state['admissions'][$project->id.':routine'] = ['key' => $project->id.'-routine-2034-12-25', 'operation_id' => 1];
    Setting::withoutEvents(fn () => Setting::query()->updateOrCreate([
        'scope_type' => SettingScopeType::Gateway, 'scope_id' => 0, 'key' => ScheduledProjectMaintenance::StateKey,
    ], ['is_secret' => false, 'value' => json_encode($state, JSON_THROW_ON_ERROR)]));

    return $group->id;
}

function guard(Project $project, ?string $hour): array
{
    $start = fn (): Operation => app(ProjectMaintenanceIntent::class)->start($project, 'observe', open: true);
    try {
        if ($hour === null) {
            $operation = $start();
        } else {
            // Use the hourly caller's key and request identity to exercise the intent's replay and conflict paths.
            $key = tickEntry($project, $hour)['keys']['observe'];
            $identity = ['id' => $project->id, 'repository' => $project->repositoryUrl(),
                'default_branch' => $project->default_branch, 'check' => $project->task_check];
            $operation = app(OperationIdempotency::class)->under('project.observe', 'native-maintenance:'.$key,
                hash('sha256', json_encode([$project->id, 'observe', $key, $identity], JSON_THROW_ON_ERROR)), $start);
        }
    } catch (ResourceOperationException $error) {
        return ['code' => $error->errorCode, 'status' => $error->status];
    }

    return ['id' => $operation->id];
}

function moveInput(Project $project, int $group, string $mode): array
{
    if ($mode === 'state-moved') {
        Task::topLevel()->where('project_id', $project->id)->findOrFail($group)->forceFill(['watched_pr_state' => 'closed'])->saveQuietly();
    } elseif ($mode === 'settings-changed') {
        $project->forceFill(['task_check' => 'composer check -- changed'])->saveQuietly();
    } elseif ($mode === 'settings-missing') {
        $project->forceFill(['task_check' => null])->saveQuietly();
    } elseif ($mode === 'restore-settings') {
        $project->forceFill(['task_check' => 'composer check'])->saveQuietly();
    } else {
        throw new InvalidArgumentException('Unknown Observe fixture change.');
    }

    return [];
}

function readFacts(Project $project, int $id, ?int $operationId): array
{
    $group = Task::topLevel()->where('project_id', $project->id)->findOrFail($id);
    $operation = $operationId === null ? null : operations($project)->findOrFail($operationId);
    $inspection = DB::table('project_inspections')->where('project_id', $project->id)->first(['revision', 'source_commit']);
    $copies = Operation::query()->where('kind', 'instance.create')->where('idempotency_key', 'maintenance:'.$group->id.':provision')->pluck('id');
    $secretMaterial = $operation === null ? '' : json_encode([$operation->input, $operation->state, $operation->result], JSON_THROW_ON_ERROR);

    return [
        'group' => ['id' => $group->id, 'state' => $group->watched_pr_state, 'number' => $group->watched_pr_number,
            'status' => $group->status->value, 'resume' => $group->maintenance['observe_resume_id'] ?? null,
            'pending' => $group->maintenance['admission_pending'] ?? null, 'capacity' => $group->capacity_wait_reason,
            'assistance' => $group->assistance_reason, 'provision' => $group->maintenance['operation_id'] ?? null,
            'copies' => $copies, 'ended_at' => $group->getRawOriginal('ended_at'), 'updated_at' => $group->getRawOriginal('updated_at')],
        'operations' => operations($project)->count(),
        'operation' => $operation === null ? null : ['id' => $operation->id, 'owner' => $operation->state['engine']['owner'] ?? null,
            'kind' => $operation->kind, 'status' => $operation->status->value,
            'swamp_run' => ($operation->state['swamp_run_id'] ?? null) !== 'engine-'.$operation->id
                || isset($operation->state['project_native_run_id']) || isset($operation->state['swamp_start']),
            'has_token' => str_contains($secretMaterial, 'stub-token-')],
        'finish' => Operation::query()->where('kind', 'tasks.maintenance_finish')->where('target_type', 'task_group')
            ->where('target_id', $id)->get(['status', 'result'])->toArray(),
        'inspection' => $inspection,
    ];
}

try {
    $request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    $project = Project::query()->findOrFail(900001);
    $result = match ($request['mode']) {
        'seed' => ['id' => seed($project, $request['shape'])],
        'tick' => tick($project, $request['hour'], $request['next'] ?? null, $request['invalid_key'] ?? false),
        'guard' => guard($project, $request['hour'] ?? null),
        'move' => moveInput($project, $request['group'], $request['change']),
        'facts' => readFacts($project, $request['group'], $request['operation'] ?? null),
        'sweep' => ['exit' => Artisan::call('project:maintenance:admit-pending'), 'output' => trim(Artisan::output())],
    };
    echo json_encode($result, JSON_THROW_ON_ERROR);
} catch (Throwable $error) {
    // Fixture errors are diagnostics. Never print a live exception payload.
    fwrite(STDERR, 'Observe fixture failed: '.$error::class.' at '.basename($error->getFile()).':'.$error->getLine()."\n");
    exit(4);
}
