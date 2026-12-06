<?php

declare(strict_types=1);

use App\Actions\Tasks\CreateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Domain\Tasks\TaskBriefContract;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

beforeEach(fn () => app(TaskExtensionState::class)->enable());

/**
 * The package-mode create_group request of the proof fixture Project 900001 with two targets, as Swamp built it. Regenerate it with
 * `deno run --allow-read tools/project-maintenance/package-request.ts` from the repository root.
 *
 * @return array<string, mixed>
 */
function packageRequest(): array
{
    return json_decode((string) file_get_contents(base_path('tests/Fixtures/project-maintenance/package-request.json')), true, flags: JSON_THROW_ON_ERROR);
}

/**
 * One raw `tasks` row, its columns in name order. The ids and the timestamps differ from run to run, so a set value becomes a placeholder.
 *
 * @return array<string, mixed>
 */
function comparableRow(int $id, int $groupId): array
{
    $row = (array) DB::table('tasks')->where('id', $id)->sole();
    ksort($row);
    foreach (['id', 'parent_id', 'created_at', 'updated_at', 'ready_at', 'auto_queued_at'] as $column) {
        if ($row[$column] !== null) {
            $row[$column] = match ($column) {
                'id' => $id === $groupId ? '<group_id>' : '<work_id>',
                'parent_id' => $row[$column] === $groupId ? '<group_id>' : '<other_id>',
                default => '<'.$column.'>',
            };
        }
    }

    return $row;
}

it("passes Orbit's package request through the rule a task meets when it leaves backlog", function (): void {
    $input = packageRequest()['input'];

    TaskBriefContract::assertLeavesBacklog($input['brief'], $input['deliverables'], []);

    expect($input['brief'])->toEndWith("\nSwamp schedule: ".packageRequest()['key']);
});

// The Rust inspection creates the same pair with raw inserts; its test compares its rows column by column with this file.
it('creates and admits the group and work row the Rust inspection must match', function (): void {
    $request = packageRequest();
    $input = $request['input'];
    $project = $request['maintenance']['project'];
    Project::query()->forceCreate(['id' => $request['project_id'], 'name' => 'detect-fixture', 'slug' => 'detect-fixture', 'repository_url' => $project['repository'],
        'default_branch' => $project['defaultBranch'], 'root' => '.', 'source_access' => 'github_app', 'task_check' => $project['check'], 'maintenance' => true]);

    // As ProjectMaintenanceProjection::admit() does, with the pending flag of slice B: the admit-pending sweep starts the provision.
    $group = app(CreateTaskGroupAction::class)->execute(new CreateTaskGroupData(
        projectId: $request['project_id'], title: $input['title'], brief: $input['brief'], status: TaskGroupStatus::Backlog, tasks: [],
        deliverables: $input['deliverables'],
    ));
    $group->update(['maintenance' => [...$request['maintenance'], 'stage' => 'provision', 'admission_pending' => true], 'status' => TaskGroupStatus::Todo]);

    $work = Task::query()->withoutGlobalScopes()->where('parent_id', $group->id)->sole();
    $pair = ['group' => comparableRow($group->id, $group->id), 'work' => comparableRow($work->id, $group->id)];
    $path = base_path('../gateway-rust/swamp/project/admission/php-pair.json');
    $encoded = json_encode($pair, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR)."\n";
    if (getenv('REGENERATE_PHP_PAIR') === '1') {
        if (! is_dir(dirname($path))) {
            mkdir(dirname($path), 0755, true);
        }
        file_put_contents($path, $encoded);
    }

    // A group with no subtask holds exactly one work row, which carries no Project of its own.
    expect(Task::query()->withoutGlobalScopes()->count())->toBe(2)
        ->and(file_exists($path))->toBeTrue()
        ->and(json_decode((string) file_get_contents($path), true, flags: JSON_THROW_ON_ERROR))->toBe($pair);
});
