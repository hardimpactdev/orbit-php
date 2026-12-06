<?php

declare(strict_types=1);

use App\Actions\Operations\CancelOperationAction;
use App\Data\Tasks\StartTaskCheckData;
use App\Domain\Instances\InstanceSourceLayout;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Projects\LifecyclePhase;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskCheckIntent;
use App\Domain\Tasks\TaskCheckKind;
use App\Domain\Tasks\TaskCheckProjection;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskPrMode;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\ProjectLifecycleStep;
use App\Models\Task;
use App\Models\TaskCheck;
use App\Support\ValidatedData;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    SwampNodeFixture::ensure();
    Queue::fake([StartAdmittedSwampRun::class]);
});

/**
 * The Swamp regression's captured tasks.check workflow intent for a container Instance workspace.
 *
 * @return array<string, mixed>
 */
function instanceCheckIntent(): array
{
    $fixture = ValidatedData::object(json_decode((string) file_get_contents(base_path('../../swamp/tests/fixtures/task-instance-workspace.json')), true, flags: JSON_THROW_ON_ERROR));

    return ValidatedData::object(ValidatedData::object($fixture['check'])['intent']);
}

/**
 * A group that owns a running container Instance on its Node, with no task VM.
 *
 * @return array{Task, Task, Instance, InstanceRuntime}
 */
function instanceCheckWorld(): array
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'work', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.71', 'public_ssh_port' => 22,
        'wireguard_ip' => '10.44.0.71', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $node->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
    $project = Project::query()->create(['name' => 'Proof', 'slug' => 'proof', 'repository_url' => 'https://github.com/example/proof.git', 'default_branch' => 'main', 'root' => 'public',
        'task_check' => instanceCheckIntent()['command']]);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Running,
        'implementer_model' => 'gpt-6.1-sol', 'reviewer_model' => 'gpt-6-astra']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'proof-instance', 'checkout_path' => '/srv/proof-instance',
        'status' => InstanceState::Active, 'branch' => 'proof-branch', 'task_workspace_owner_id' => $group->id, 'starting_commit' => str_repeat('c', 40)]);
    $runtime = InstanceRuntime::query()->create(['node_id' => $node->id, 'power_state' => 'running', 'runtime_version' => 'test', 'agent_version' => 'test', 'instance_id' => $instance->id,
        'incus_project' => 'alternate-proof', 'container_name' => 'proof-instance', 'bridge_address' => '10.253.0.5', 'seed_commit' => str_repeat('c', 40)]);
    $group->update(['taskable_type' => $instance->getMorphClass(), 'taskable_id' => $instance->id]);
    $subtask = Task::query()->create(['parent_id' => $group->id, 'position' => 1, 'title' => 'Change the app', 'brief' => 'Change it.', 'status' => 'todo',
        'deliverables' => instanceCheckIntent()['deliverables']]);

    return [$group->refresh(), $subtask, $instance, $runtime];
}

/** A check of the copy's subtask as admission records it once its plan binds: the captured intent on a queued Operation. */
function instanceCheckOperation(Task $group, Task $subtask, TaskCheckKind $phase): Operation
{
    $intent = app(TaskCheckIntent::class)->capture($group, new StartTaskCheckData($subtask->id, $phase));

    return Operation::query()->create(['kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $group->id,
        'node_id' => $intent['node_id'], 'status' => OperationStatus::Queued, 'input' => $intent, 'state' => []]);
}

it('projects a signed baseline only when its snapshots and the observed invocation match', function (bool $valid): void {
    [$group, $subtask, $instance] = instanceCheckWorld();
    $operation = instanceCheckOperation($group, $subtask, TaskCheckKind::Baseline);
    $operation->forceFill([
        'status' => OperationStatus::Running, 'lock_key' => 'instance:'.$instance->id,
        'state' => [
            'swamp_run_id' => 'engine-'.$operation->id,
            'engine' => ['owner' => 'rust', 'receipt_plan' => ['kind' => 'tasks.check'],
                'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_outcome' => ['status' => 'succeeded']],
        ],
    ])->save();
    $snapshot = ['head' => str_repeat('c', 40), 'tree' => str_repeat('d', 40), 'git_dir' => '/srv/workspace/.git'];
    $id = str_repeat('a', 32);
    foreach ([
        'handed' => $snapshot,
        'launch-project' => ['invocation' => $id, 'state' => 'running'],
        'observe-project' => ['invocation' => $valid ? $id : str_repeat('b', 32), 'state' => 'finished', 'exit_code' => 0],
        'receipt' => ['parts' => null],
        'before' => $snapshot,
        'after' => [...$snapshot, 'changed' => [], 'changed_count' => 0],
        'output' => ['state' => 'present', 'output' => '', 'truncated' => false],
    ] as $name => $receipt) {
        OperationEngineStep::query()->create([
            'operation_id' => $operation->id, 'name' => $name, 'node_id' => $operation->node_id,
            'action' => 'proof.noop', 'target' => (string) $operation->node_id, 'after' => [],
            'status' => 'done', 'budget_ms' => 1000, 'resend_ms' => 1000, 'output' => json_encode($receipt, JSON_THROW_ON_ERROR),
        ]);
    }

    app(TaskCheckProjection::class)->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe($valid ? OperationStatus::Succeeded : OperationStatus::Failed)
        ->and($operation->lock_key)->toBeNull();
    $check = TaskCheck::query()->sole();
    expect($check->status->value)->toBe($valid ? 'passed' : 'failed');
    if ($valid) {
        expect($check->head_after)->toBe($snapshot['head'])
            ->and($check->tree_after)->toBe($snapshot['tree'])
            ->and($check->output)->toBe('Task check PASSED');
    }
})->with([true, false]);

it('captures a check in the recorded container Instance without a task VM', function (): void {
    [$group, $subtask, $instance, $runtime] = instanceCheckWorld();

    $intent = app(TaskCheckIntent::class)->capture($group, new StartTaskCheckData($subtask->id, TaskCheckKind::Handoff));

    $workspace = ValidatedData::object($intent['workspace']);
    expect($intent['node_id'])->toBe($runtime->node_id)
        ->and($intent['checkout_path'])->toBe('/srv/workspace')
        ->and($intent['check_name'])->toBeNull()
        ->and($intent)->not->toHaveKey('execution_secrets')
        ->and($workspace['runtime'])->toBe(['project' => 'alternate-proof', 'name' => 'proof-instance'])
        ->and($workspace['branch'])->toBe('proof-branch')
        ->and($workspace['snapshot_id'])->toMatch('/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/')
        ->and(array_diff_key(ValidatedData::object($intent['copy_base']), ['git_authorization' => true]))->toBe([
            'repository' => 'https://github.com/example/proof.git', 'default_branch' => 'main', 'start' => str_repeat('c', 40),
            'mirror' => '/var/lib/orbit/instance-repositories/'.$instance->id.'.git', 'source_mirror' => ''])
        ->and(data_get($intent, 'copy_base.git_authorization.key'))->toMatch('/^task-sync-token-[a-f0-9-]{36}$/')
        ->and(Operation::query()->where('kind', 'task_vm.resume')->count())->toBe(0)
        ->and(TaskCheck::query()->sole()->status->value)->toBe('running');
});

it('answers 409 tasks.executor_unavailable for a check its Node cannot run, and records nothing', function (TaskCheckKind $phase): void {
    [$group, $subtask] = instanceCheckWorld();

    expect(fn () => app(TaskCheckIntent::class)->start($group, new StartTaskCheckData($subtask->id, $phase), 'test', null))
        ->toThrow(fn (ResourceOperationException $refusal) => expect([$refusal->errorCode, $refusal->status])->toBe(['tasks.executor_unavailable', 409]));
    expect(TaskCheck::query()->count())->toBe(0)
        ->and(Operation::query()->count())->toBe(0);
})->with([TaskCheckKind::Baseline, TaskCheckKind::Handoff]);

it('refuses container checks that need hosted CI or a stopped runtime before recording a check', function (Closure $arrange, TaskCheckKind $phase, string $code): void {
    [$group, $subtask, $instance, $runtime] = instanceCheckWorld();
    $arrange($group, $runtime);

    expect(fn () => app(TaskCheckIntent::class)->start($group->refresh(), new StartTaskCheckData($subtask->id, $phase), 'test', null))
        ->toThrow(fn (ResourceOperationException $exception) => expect($exception->errorCode)->toBe($code));
    expect(TaskCheck::query()->count())->toBe(0)
        ->and(Operation::query()->count())->toBe(0);
})->with([
    'hosted handoff CI' => [fn (Task $group) => $group->project->update(['review_and_merge' => true, 'merge_check' => 'Required', 'source_access' => ProjectSourceAccess::GitHubApp]), TaskCheckKind::Handoff, 'tasks.instance_hosted_check_unavailable'],
    'stopped runtime' => [fn (Task $group, InstanceRuntime $runtime) => $runtime->update(['power_state' => 'stopped']), TaskCheckKind::Handoff, 'tasks.instance_not_running'],
    'no recorded branch' => [fn (Task $group) => Instance::query()->whereKey($group->taskable_id)->update(['branch' => null]), TaskCheckKind::Handoff, 'tasks.no_workspace'],
]);

/** Two setup steps on the Project, the last one Gateway-owned, as on the Orbit Project. */
function instanceCheckSetupSteps(Task $group): void
{
    foreach ([['install', 'composer install --no-interaction', 45], ['caches', '@orbit/ci-caches', 60]] as $position => [$name, $command, $seconds]) {
        ProjectLifecycleStep::query()->create(['project_id' => $group->project_id, 'phase' => LifecyclePhase::Setup->value, 'position' => $position + 1,
            'name' => $name, 'command' => $command, 'timeout_seconds' => $seconds]);
    }
}

it('runs a container baseline without the setup steps, because the copied seed already ran them', function (): void {
    [$group, $subtask] = instanceCheckWorld();
    instanceCheckSetupSteps($group);

    $intent = app(TaskCheckIntent::class)->capture($group->refresh(), new StartTaskCheckData($subtask->id, TaskCheckKind::Baseline));

    expect($intent['phase'])->toBe('baseline')
        ->and($intent['setup'])->toBe([])
        ->and($intent['command'])->toBe($group->project->task_check)
        ->and($intent['deliverables'])->toBe([])
        // A baseline brings in no base, so it names no read token.
        ->and($intent)->not->toHaveKey('copy_base')
        ->and(TaskCheck::query()->sole()->kind)->toBe(TaskCheckKind::Baseline);
});

// The task VM check is removed with the task VMs (docs/reference/old-paths.md): a group whose workspace sat on a task VM has no task copy.
it('refuses a check of a group whose workspace is on a task VM by name, and records no check row', function (TaskCheckKind $phase): void {
    [$group, $subtask, $instance] = instanceCheckWorld();
    $guest = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'tvm-598', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '10.44.0.137', 'public_ssh_port' => 22,
        'wireguard_ip' => '10.44.0.137', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $instance->update(['task_workspace_owner_id' => null]);
    $workspace = Instance::query()->create(['project_id' => $group->project_id, 'node_id' => $guest->id, 'name' => 'workspace', 'source_layout' => InstanceSourceLayout::Checkout,
        'source_prepare_id' => 'prepare', 'checkout_path' => '/home/orbit/apps/proof/workspace', 'task_workspace_owner_id' => $group->id, 'status' => InstanceState::Active]);
    $group->update(['taskable_type' => $workspace->getMorphClass(), 'taskable_id' => $workspace->id]);

    expect(fn () => app(TaskCheckIntent::class)->start($group->refresh(), new StartTaskCheckData($subtask->id, $phase), 'test', null))
        ->toThrow(fn (ResourceOperationException $refusal) => expect([$refusal->errorCode, $refusal->getMessage()])->toBe(['tasks.no_workspace', 'The group requires its task copy.']))
        ->and($subtask->checks()->count())->toBe(0)
        ->and(Operation::query()->where('kind', 'tasks.check')->exists())->toBeFalse();
})->with([TaskCheckKind::Baseline, TaskCheckKind::Handoff]);

/** Runs a handoff check of the copy's subtask to its terminal result with this outcome, as its planner decided it. */
function instanceCheckFinished(Task $group, Task $subtask, string $outcome, string $status = 'succeeded'): TaskCheck
{
    $head = str_repeat('a', 40);
    $operation = executorHandoffCheck(['outcome' => $outcome, 'exit_code' => $outcome === 'passed' ? 0 : 1, 'deliverables' => [], 'failed_deliverables' => [],
        'head_before' => $head, 'tree_before' => str_repeat('b', 40), 'head' => $head, 'tree' => str_repeat('b', 40), 'changed_paths' => [],
        'evidence' => null, 'handed_off_head' => $head, 'handed_off_tree' => str_repeat('b', 40),
        'commit' => $outcome === 'passed' ? str_repeat('d', 40) : null, 'merge' => null], $status, world: [$group, $subtask]);
    app(TaskCheckProjection::class)->applyReceipt($operation);

    return TaskCheck::query()->sole();
}

it('records the mode in effect on a passed handoff check of a task copy', function (?TaskPrMode $group, string $gateway, TaskPrMode $recorded): void {
    config(['orbit.tasks.pr_mode' => $gateway]);
    [$owner, $subtask] = instanceCheckWorld();
    $owner->update(['pr_mode' => $group]);

    expect(instanceCheckFinished($owner->refresh(), $subtask, 'passed')->pr_mode)->toBe($recorded);
})->with([
    'the Gateway default' => [null, 'review_before_pr', TaskPrMode::ReviewBeforePr],
    'the Gateway in pr_when_done' => [null, 'pr_when_done', TaskPrMode::PrWhenDone],
    'the group' => [TaskPrMode::PrWhenDone, 'review_before_pr', TaskPrMode::PrWhenDone],
]);

it('records no mode on a check that did not pass, and none when the Gateway setting is no mode', function (string $outcome, string $gateway): void {
    config(['orbit.tasks.pr_mode' => $gateway]);
    [$owner, $subtask] = instanceCheckWorld();

    $check = instanceCheckFinished($owner, $subtask, $outcome);

    expect($check->status->value)->toBe($outcome)->and($check->pr_mode)->toBeNull();
})->with([
    'failed' => ['failed', 'pr_when_done'],
    'invalid setting' => ['passed', 'merge_when_green'],
]);

it('asks only a gated group\'s handoff check to keep the handed-off work as it was (docs/reference/tasks.md#the-delivery-gate)', function (): void {
    [$group, $subtask] = instanceCheckWorld();
    $ungated = app(TaskCheckIntent::class)->capture($group, new StartTaskCheckData($subtask->id, TaskCheckKind::Handoff));
    $group->update(['handoffs_gated' => true]);
    $gated = app(TaskCheckIntent::class)->capture($group->refresh(), new StartTaskCheckData($subtask->id, TaskCheckKind::Handoff));

    expect($ungated['handoff_gate'])->toBeFalse()
        ->and($gated['handoff_gate'])->toBeTrue();
});

/** A handoff check whose planner ran and recorded `$decision`, with the step answers that carry its output. */
function executorHandoffCheck(array $decision, string $status = 'succeeded', array $outputs = [], ?array $world = null): Operation
{
    [$group, $subtask] = $world ?? instanceCheckWorld();
    $instance = Instance::query()->findOrFail($group->taskable_id);
    $operation = instanceCheckOperation($group, $subtask, TaskCheckKind::Handoff);
    $operation->forceFill([
        'status' => OperationStatus::Running, 'lock_key' => 'instance:'.$instance->id,
        'input' => [...$operation->input, 'plan' => ['units' => []], 'base_state' => 'merged'],
        'result' => ['base_operation_id' => 77],
        'state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => ['owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 2000,
            'receipt_plan' => ['kind' => 'tasks.check', 'dynamic' => true], 'receipt_outcome' => ['status' => $status], 'receipt_result' => $decision]],
    ])->save();
    foreach (['receipt' => ['parts' => null], 'output-project' => ['state' => 'present', 'output' => "Tests: 3 passed\n"], ...$outputs] as $name => $output) {
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $operation->node_id, 'action' => 'proof.noop',
            'target' => (string) $operation->node_id, 'after' => [], 'status' => 'done', 'budget_ms' => 1000, 'resend_ms' => 1000,
            'output' => json_encode($output, JSON_THROW_ON_ERROR)]);
    }

    return $operation;
}

it('projects a handoff check from the decision its planner recorded, with the commit and its base', function (): void {
    $head = str_repeat('a', 40);
    $operation = executorHandoffCheck(['outcome' => 'passed', 'exit_code' => 0, 'deliverables' => [['id' => 'test', 'outcome' => 'passed', 'failures' => []]],
        'failed_deliverables' => [], 'head_before' => $head, 'tree_before' => str_repeat('b', 40), 'head' => $head, 'tree' => str_repeat('b', 40),
        'changed_paths' => [], 'evidence' => ['start' => null, 'diff' => [], 'commands' => ['test' => ['exit_code' => 0, 'unit' => 'd0']]],
        'handed_off_head' => $head, 'handed_off_tree' => str_repeat('b', 40), 'commit' => str_repeat('c', 40), 'merge' => null],
        outputs: ['output-d0' => ['state' => 'present', 'output' => 'ok']]);

    app(TaskCheckProjection::class)->applyReceipt($operation);

    $result = $operation->refresh()->result;
    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and(TaskCheck::query()->sole()->status->value)->toBe('passed')
        ->and($result['commit'])->toBe(str_repeat('c', 40))
        ->and($result['base'])->toBe('merged')->and($result['base_operation_id'])->toBe(77)
        ->and($result['output'])->toBe("Tests: 3 passed\nDeliverables\n  test: passed, exit 0\nTask check PASSED");
});

it('never passes a handoff check whose planner decided it failed, and names the deliverable', function (): void {
    $head = str_repeat('a', 40);
    $operation = executorHandoffCheck(['outcome' => 'failed', 'exit_code' => 0, 'failed_deliverables' => ['test'],
        'deliverables' => [['id' => 'test', 'outcome' => 'failed', 'failures' => ['test: the required command did not pass.']]],
        'head_before' => $head, 'tree_before' => $head, 'head' => $head, 'tree' => $head, 'changed_paths' => [],
        'evidence' => ['start' => null, 'diff' => [], 'commands' => ['test' => ['exit_code' => 2, 'unit' => 'd0']]], 'handed_off_head' => $head, 'handed_off_tree' => $head],
        outputs: ['output-d0' => ['state' => 'present', 'output' => "assertion failed\n"]]);

    app(TaskCheckProjection::class)->applyReceipt($operation);

    $result = $operation->refresh()->result;
    expect(TaskCheck::query()->sole()->status->value)->toBe('failed')
        ->and($result['commit'])->toBeNull()
        ->and($result['output'])->toEndWith("    Last lines of test:\n      assertion failed\nTask check FAILED: deliverable test did not pass");
});

it('keeps a fails_on_base run on the start tree in the evidence of a handoff check', function (): void {
    $head = str_repeat('a', 40);
    $operation = executorHandoffCheck(['outcome' => 'passed', 'exit_code' => 0, 'failed_deliverables' => [],
        'deliverables' => [['id' => 'bug', 'outcome' => 'passed', 'failures' => []]],
        'head_before' => $head, 'tree_before' => $head, 'head' => $head, 'tree' => $head, 'changed_paths' => [],
        'evidence' => ['start' => $head, 'diff' => [], 'commands' => ['bug' => ['exit_code' => 0, 'unit' => 'd0', 'base_started' => true, 'base_exit_code' => 1, 'base_unit' => 'b0']]],
        'handed_off_head' => $head, 'handed_off_tree' => $head, 'commit' => str_repeat('c', 40), 'merge' => null],
        outputs: ['output-d0' => ['state' => 'present', 'output' => 'ok'], 'output-b0' => ['state' => 'present', 'output' => "1 failed\n"]]);

    app(TaskCheckProjection::class)->applyReceipt($operation);

    expect($operation->refresh()->result['evidence']['commands']['bug'])
        ->toBe(['exit_code' => 0, 'output' => 'ok', 'base_started' => true, 'base_exit_code' => 1, 'base_output' => "1 failed\n"]);
});

it('fails a handoff check on a merge conflict with the conflicting paths', function (): void {
    $operation = executorHandoffCheck(['error_code' => 'tasks.check_conflict', 'conflicting_paths' => ['app/A.php'], 'conflicting_more' => 0], 'failed');

    app(TaskCheckProjection::class)->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('tasks.check_conflict')
        ->and($operation->result['conflicting_paths'])->toBe(['app/A.php']);
});

/** A handoff check that waits for its base sync, as TaskCheckBase::admit records it. */
function executorWaitingHandoff(): array
{
    [$group, $subtask, $instance] = instanceCheckWorld();
    $intent = app(TaskCheckIntent::class)->capture($group, new StartTaskCheckData($subtask->id, TaskCheckKind::Handoff));
    $sync = Operation::query()->create(['kind' => 'tasks.sync', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => $instance->node_id,
        'status' => OperationStatus::Running, 'input' => ['group_id' => $group->id, 'instance_id' => $instance->id], 'state' => []]);
    $check = Operation::query()->create(['kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => $instance->node_id,
        'status' => OperationStatus::Running, 'input' => $intent, 'result' => ['base_operation_id' => $sync->id], 'state' => []]);

    return [$check, $sync];
}

it('fails a waiting handoff check whose Node cannot run its plan when its sync ends, with the base unavailable', function (): void {
    [$check, $sync] = executorWaitingHandoff();

    app(OperationStore::class)->change($sync, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => 'instance.sync_base_failed']);

    expect($check->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($check->error_code)->toBe('tasks.executor_unavailable')
        ->and($check->result['base'])->toBe('unavailable')
        ->and(TaskCheck::query()->sole()->status->value)->toBe('failed');
});

it('cancels the base sync with a waiting handoff check', function (): void {
    [$check, $sync] = executorWaitingHandoff();

    app(CancelOperationAction::class)->execute($check);

    expect($check->refresh()->status)->toBe(OperationStatus::Cancelled)
        ->and(TaskCheck::query()->sole()->status->value)->toBe('cancelled')
        ->and($sync->refresh()->cancel_requested_at !== null || $sync->status->terminal())->toBeTrue();
});
