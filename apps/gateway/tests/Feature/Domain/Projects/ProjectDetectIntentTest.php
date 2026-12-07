<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectMaintenanceIntent;
use App\Domain\Projects\ProjectRustSettlement;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A maintained Project and the Gateway Node; `$rust` configures the Rust plan, whose worker this test cannot reach. */
function detectFixture(bool $rust = false, string $kind = 'project.detect'): Project
{
    $gateway = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    if ($rust) {
        config(['orbit.rust_families' => 'project', 'orbit.engine.kinds' => [$kind], 'orbit.rust_engine_socket' => '/fixture/worker.sock']);
    }

    return Project::query()->create(['name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'root' => '.', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true]);
}

// The admitted path (a Rust local plan on the Gateway Node, no Swamp start) needs a live worker: the
// project:maintenance:inspect proof job covers it.
it('refuses an inspection on a Gateway that cannot run the plan, with or without open, recording nothing', function (bool $rust, bool $open, string $code): void {
    $project = detectFixture($rust);

    expect(fn () => app(ProjectMaintenanceIntent::class)->start($project, 'detect', open: $open))
        ->toThrow(fn (ResourceOperationException $exception) => expect([$exception->errorCode, $exception->status])->toBe([$code, 409]))
        ->and(Operation::query()->count())->toBe(0);
})->with([
    'no Rust plan' => [false, false, 'project.executor_unavailable'],
    'open with no Rust plan' => [false, true, 'project.executor_unavailable'],
    'a Rust plan whose worker does not answer' => [true, false, 'project.executor_unavailable'],
]);

it('schedules an inspection deadline with its start, so a run that never ends times out', function (string $kind, ?string $deadline): void {
    $project = detectFixture();
    $operation = Operation::query()->create(['kind' => $kind, 'target_type' => 'project', 'target_id' => $project->id, 'node_id' => null,
        'input' => [], 'status' => OperationStatus::Queued, 'sequence' => 1, 'attempts' => 1]);
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->with($operation->id);
    $bus->shouldReceive('scheduleDeadline')->times($deadline === null ? 0 : 1)
        ->withArgs(fn (int $id, string $step, int $sends, int $at): bool => [$id, $step, $sends] === [$operation->id, $deadline, 1]
            && $at === $operation->refresh()->state['engine']['deadline_ms'] + 1000);
    app()->instance(MachineBus::class, $bus);

    app(ProjectRustSettlement::class)->bind($operation);
})->with([
    'an inspection' => ['project.detect', 'detect'],
    'an observation' => ['project.observe', 'observe'],
    'a routine' => ['project.routine', null],
]);

it('refuses scheduled observe admission without a worker, with no task change or Operation', function (bool $rust): void {
    $project = detectFixture($rust, 'project.observe');
    $group = Task::topLevel()->create([
        'project_id' => $project->id, 'title' => 'Watch a pull request', 'brief' => 'Update',
        'status' => 'todo', 'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/42', 'watched_pr_state' => 'open',
    ]);
    $before = $group->refresh()->getAttributes();
    expect(fn () => app(ProjectMaintenanceIntent::class)->start($project, 'observe'))
        ->toThrow(fn (ResourceOperationException $exception) => expect([$exception->errorCode, $exception->status])->toBe(['project.executor_unavailable', 409]))
        ->and(Operation::query()->count())->toBe(0)
        ->and($group->refresh()->getAttributes())->toBe($before);
})->with(['unselected family' => [false], 'unreachable worker' => [true]]);
