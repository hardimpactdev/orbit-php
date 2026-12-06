<?php

declare(strict_types=1);

use App\Actions\Tasks\StartTaskProvisionAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskSchedule;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Console\Scheduling\Event;
use Illuminate\Console\Scheduling\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

uses(LazilyRefreshDatabase::class);

beforeEach(fn () => app(TaskExtensionState::class)->enable());

/** A todo maintenance group that the Rust inspection admitted: it waits for its provision. */
function pendingGroup(array $attributes = []): Task
{
    $project = Project::query()->create(['name' => 'launch', 'slug' => 'launch-'.Str::random(6), 'repository_url' => 'https://github.com/nckrtl/launch-'.Str::lower(Str::random(6)).'.git',
        'default_branch' => 'main', 'root' => '.', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true]);

    return Task::query()->create([...['project_id' => $project->id, 'title' => 'Update dependencies', 'brief' => 'Maintenance', 'status' => TaskGroupStatus::Todo,
        'maintenance' => ['mode' => 'package', 'stage' => 'provision', 'admission_pending' => true]], ...$attributes]);
}

/** A provision start that records its caller and start identity, and answers with an Operation or the given refusal. */
function recordedProvisions(?ResourceOperationException $refusal = null): object
{
    $provisions = new class($refusal)
    {
        /** @var list<array<string, mixed>> */
        public array $calls = [];

        public function __construct(private readonly ?ResourceOperationException $refusal) {}

        public function execute(Task $group, string $triggeredBy, ?string $requestId): Operation
        {
            $identity = app(OperationIdempotency::class);
            $this->calls[] = ['group' => $group->id, 'by' => $triggeredBy, 'request' => $requestId,
                'kind' => $identity->kind, 'key' => $identity->key, 'fingerprint' => $identity->fingerprint];
            if ($this->refusal !== null) {
                throw $this->refusal;
            }

            return Operation::query()->create(['kind' => 'tasks.provision', 'target_type' => 'task', 'target_id' => $group->id, 'node_id' => null,
                'input' => [], 'status' => OperationStatus::Queued, 'sequence' => 1, 'attempts' => 1]);
        }
    };
    app()->instance(StartTaskProvisionAction::class, $provisions);

    return $provisions;
}

it('starts the provision of a pending group under the key, fingerprint and caller of the projection', function (): void {
    $provisions = recordedProvisions();
    $group = pendingGroup();

    expect(Artisan::call('project:maintenance:admit-pending'))->toBe(0)
        ->and(Artisan::output())->toContain('"started_group_ids":['.$group->id.']');

    $key = 'maintenance:'.$group->id.':provision';
    $operation = Operation::query()->where('kind', 'tasks.provision')->sole();
    expect($provisions->calls)->toBe([['group' => $group->id, 'by' => 'project-maintenance', 'request' => null,
        'kind' => 'tasks.provision', 'key' => $key, 'fingerprint' => hash('sha256', $key)]])
        ->and($group->refresh()->maintenance)->toBe(['mode' => 'package', 'stage' => 'provision', 'admission_pending' => false, 'operation_id' => $operation->id]);

    // The group no longer waits: the next tick starts nothing.
    Artisan::call('project:maintenance:admit-pending');
    expect($provisions->calls)->toHaveCount(1);
});

it('keeps a group pending with its reason on a capacity refusal, and the next tick skips it', function (string $code): void {
    $provisions = recordedProvisions(new ResourceOperationException($code, 'No Node has room for this task now.', 409));
    $group = pendingGroup();

    Artisan::call('project:maintenance:admit-pending');
    Artisan::call('project:maintenance:admit-pending');

    $group->refresh();
    expect($provisions->calls)->toHaveCount(1)
        ->and($group->maintenance['admission_pending'])->toBeTrue()
        ->and($group->capacity_wait_reason)->toBe('No Node has room for this task now.')
        ->and($group->assistance_requested)->toBeFalse();
})->with(['tasks.capacity_unavailable', 'tasks.node_full']);

it('asks for assistance when the provision is refused for any other reason', function (): void {
    recordedProvisions(new ResourceOperationException('tasks.vm_removed', 'The task VM was removed.', 422));
    $group = pendingGroup();

    Artisan::call('project:maintenance:admit-pending');

    $group->refresh();
    expect($group->assistance_requested)->toBeTrue()
        ->and($group->assistance_kind)->toBe(AssistanceKind::Failure)
        ->and($group->assistance_reason)->toBe('Maintenance provision admission refused: tasks.vm_removed')
        ->and($group->maintenance['admission_pending'])->toBeTrue();
});

it('skips a group that is not due for the sweep', function (Closure $prepare): void {
    $provisions = recordedProvisions();
    $prepare(pendingGroup());

    expect(Artisan::call('project:maintenance:admit-pending'))->toBe(0)
        ->and(Artisan::output())->toBe('')
        ->and($provisions->calls)->toBe([]);
})->with([
    'one that asks for assistance' => [fn (Task $group) => TaskAssistance::apply($group, AssistanceKind::Failure, reason: 'A person must look.')],
    'one under an execution hold' => [fn (Task $group) => $group->update(['watched_pr_completion' => 'merged'])],
    'one that waits for capacity' => [fn (Task $group) => $group->update(['capacity_wait_reason' => 'No Node has room for this task now.'])],
    'one with no pending flag' => [fn (Task $group) => $group->update(['maintenance' => ['mode' => 'package', 'stage' => 'provision']])],
    'one whose flag is false' => [fn (Task $group) => $group->update(['maintenance' => ['mode' => 'package', 'stage' => 'provision', 'admission_pending' => false]])],
    'one in backlog' => [fn (Task $group) => $group->update(['status' => TaskGroupStatus::Backlog])],
]);

it('does nothing beyond its one read when no group is pending', function (): void {
    $provisions = recordedProvisions();
    pendingGroup(['maintenance' => null]);

    DB::enableQueryLog();
    expect(Artisan::call('project:maintenance:admit-pending'))->toBe(0);
    $queries = collect(DB::getQueryLog())->pluck('query')->filter(fn (string $query): bool => str_contains($query, '"tasks"'));
    DB::disableQueryLog();

    expect(Artisan::output())->toBe('')
        ->and($provisions->calls)->toBe([])
        ->and($queries)->toHaveCount(1)
        ->and($queries->first())->toStartWith('select');
});

it('does nothing while the tasks extension is off', function (): void {
    $provisions = recordedProvisions();
    pendingGroup();
    app(TaskExtensionState::class)->disable();

    Artisan::call('project:maintenance:admit-pending');

    expect($provisions->calls)->toBe([]);
});

it('runs the sweep every minute with the lock and overlap of the task jobs', function (): void {
    $schedule = new Schedule;
    app(TaskSchedule::class)->register($schedule);
    $events = collect($schedule->events())->keyBy(fn (Event $event): string => (string) ($event->description ?: Str::after((string) $event->command, 'artisan\' ')));
    $sweep = $events->get('project:maintenance:admit-pending');
    $gate = $events->get('task:pr-gate');

    expect($sweep)->toBeInstanceOf(Event::class)
        ->and($sweep->expression)->toBe('* * * * *')
        ->and([$sweep->withoutOverlapping, $sweep->expiresAt])->toBe([$gate->withoutOverlapping, $gate->expiresAt])
        ->and($sweep->withoutOverlapping)->toBeTrue()
        ->and($sweep->expiresAt)->toBe(5)
        ->and($sweep->filtersPass(app()))->toBeTrue();
    // Like the task jobs, it runs only while the tasks extension is on.
    app(TaskExtensionState::class)->disable();
    expect($sweep->filtersPass(app()))->toBeFalse();
});

it('consumes an observe capacity retry with its outcome and skips the next minute', function (?string $code): void {
    $provisions = recordedProvisions($code === null ? null : new ResourceOperationException($code, 'No room now.', 409));
    $group = pendingGroup(['capacity_wait_reason' => 'Prior capacity wait',
        'maintenance' => ['mode' => 'package', 'admission_pending' => true, 'observe_resume_id' => 42]]);

    Artisan::call('project:maintenance:admit-pending');
    expect(Artisan::output())->toContain('"started_group_ids":['.$group->id.']');
    Artisan::call('project:maintenance:admit-pending');

    expect(Artisan::output())->toBe('')
        ->and($provisions->calls)->toHaveCount(1)
        ->and($group->refresh()->maintenance)->not->toHaveKey('observe_resume_id')
        ->and($group->maintenance['admission_pending'])->toBe($code !== null);
    if ($code === null) {
        expect($group->capacity_wait_reason)->toBeNull()->and($group->maintenance['operation_id'])->toBeInt();
    } elseif ($code === 'tasks.node_full') {
        expect($group->capacity_wait_reason)->toBe('No room now.');
    } else {
        expect($group->assistance_reason)->toBe('Maintenance provision admission refused: '.$code);
    }
})->with(['success' => [null], 'capacity refusal' => ['tasks.node_full'], 'assistance' => ['tasks.vm_runtime_removed']]);

it('clears a stale observe request without attempting provision', function (Closure $prepare): void {
    $provisions = recordedProvisions();
    $group = pendingGroup(['maintenance' => ['admission_pending' => true, 'observe_resume_id' => 42]]);
    $prepare($group);

    Artisan::call('project:maintenance:admit-pending');

    expect(Artisan::output())->toBe('')
        ->and($provisions->calls)->toBe([])
        ->and($group->refresh()->maintenance)->not->toHaveKey('observe_resume_id');
})->with([
    'ended' => [fn (Task $group) => $group->update(['status' => TaskGroupStatus::Completed])],
    'held' => [fn (Task $group) => $group->update(['watched_pr_completion' => 'merged'])],
    'assisted' => [fn (Task $group) => TaskAssistance::apply($group, AssistanceKind::Failure, reason: 'A person must look.')],
]);
