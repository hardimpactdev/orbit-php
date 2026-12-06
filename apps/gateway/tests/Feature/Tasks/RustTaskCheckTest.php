<?php

declare(strict_types=1);

use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\RustTaskCheck;
use App\Domain\Tasks\TaskInstanceWorkspace;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

const RustCheckHead = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
const RustCheckTree = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';

beforeEach(function (): void {
    $this->node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7', 'user' => 'orbit',
    ]));
    // One finished baseline check with its step outputs; `$steps` replaces or removes any of them.
    $this->check = function (array $steps = [], string $status = 'succeeded', ?string $command = 'composer test'): Operation {
        $operation = Operation::query()->create(['kind' => OperationKinds::TasksCheck, 'target_type' => 'task_group', 'target_id' => 7,
            'node_id' => $this->node->id, 'status' => OperationStatus::Running,
            'input' => ['subtask' => 8, 'check_id' => 9, 'phase' => 'baseline', 'command' => $command, 'base' => ''],
            'state' => ['engine' => ['owner' => 'rust', 'started_ms' => 1_000, 'finished_ms' => 2_000, 'receipt_outcome' => ['status' => $status]]]]);
        $snapshot = ['head' => RustCheckHead, 'tree' => RustCheckTree, 'git_dir' => TaskInstanceWorkspace::Root.'/.git'];
        $outputs = [
            'handed' => $snapshot, 'before' => $snapshot, 'after' => [...$snapshot, 'changed' => [], 'changed_count' => 0],
            'receipt' => ['parts' => [['name' => 'Pest', 'result' => 'passed', 'seconds' => 2]]],
            'launch-project' => ['invocation' => str_repeat('c', 32), 'state' => 'running'],
            'observe-project' => ['invocation' => str_repeat('c', 32), 'state' => 'finished', 'result' => 'success', 'exit_code' => 0],
            'output' => ['state' => 'present', 'output' => "Tests: 12 passed\n", 'truncated' => false],
            ...$steps,
        ];
        foreach (array_filter($outputs, static fn ($output): bool => $output !== null) as $name => $output) {
            OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $this->node->id,
                'action' => 'fixture', 'target' => (string) $this->node->id, 'after' => [], 'budget_ms' => 1000, 'resend_ms' => 1000,
                'status' => 'done', 'output' => json_encode($output, JSON_THROW_ON_ERROR)]);
        }

        return $operation;
    };
});

it('passes a baseline whose Project command exits 0, with its redacted tail, part table and handed-off tree', function (): void {
    $outcome = app(RustTaskCheck::class)->outcome(($this->check)());

    expect($outcome['status'])->toBe('succeeded')
        ->and($outcome['result'])->toMatchArray([
            'outcome' => 'passed', 'exit_code' => 0, 'output' => "Tests: 12 passed\nTask check PASSED",
            'head' => RustCheckHead, 'tree' => RustCheckTree, 'handed_off_head' => RustCheckHead, 'subtask_start_commit' => RustCheckHead,
            'parts' => [['name' => 'Pest', 'result' => 'passed', 'seconds' => 2]], 'changed_paths' => [], 'evidence' => null,
        ]);
});

it('fails a baseline whose Project command exits non-zero, as a settled check, not a failed Operation', function (): void {
    $outcome = app(RustTaskCheck::class)->outcome(($this->check)(['observe-project' => [
        'invocation' => str_repeat('c', 32), 'state' => 'failed', 'result' => 'exit-code', 'exit_code' => 2]]));

    expect($outcome['status'])->toBe('succeeded')
        ->and($outcome['result']['outcome'])->toBe('failed')
        ->and($outcome['result']['exit_code'])->toBe(2)
        ->and($outcome['result']['output'])->toEndWith("\nTask check FAILED");
});

it('reports the work moving during the check as changed, with the changed paths', function (): void {
    $moved = ['head' => RustCheckHead, 'tree' => str_repeat('d', 40), 'git_dir' => TaskInstanceWorkspace::Root.'/.git',
        'changed' => [['status' => 'M', 'path' => 'app/Kernel.php']], 'changed_count' => 1];

    $result = app(RustTaskCheck::class)->outcome(($this->check)(['after' => $moved]))['result'];

    expect($result['outcome'])->toBe('changed')->and($result['changed_paths'])->toBe(['app/Kernel.php'])
        ->and($result['output'])->toEndWith('Task check CHANGED');
});

it('fails the phase, keeping the part table, when the command ended without an exit code', function (): void {
    $outcome = app(RustTaskCheck::class)->outcome(($this->check)(['observe-project' => [
        'invocation' => str_repeat('c', 32), 'state' => 'failed', 'result' => 'timeout', 'exit_code' => null]]));

    expect($outcome['status'])->toBe('failed')
        ->and($outcome['result']['error_code'])->toBe('tasks.workspace_phase_failed')
        ->and($outcome['result']['parts'][0]['name'])->toBe('Pest');
});

it('answers tasks.repository_execution_unknown for missing output, another invocation or another Git folder', function (array $steps): void {
    $outcome = app(RustTaskCheck::class)->outcome(($this->check)($steps));

    expect($outcome['status'])->toBe('failed')->and($outcome['result']['error_code'])->toBe('tasks.repository_execution_unknown');
})->with([
    'no output' => [['output' => ['state' => 'absent']]],
    'another invocation' => [['observe-project' => ['invocation' => str_repeat('e', 32), 'state' => 'finished', 'exit_code' => 0]]],
    'another Git folder' => [['before' => ['head' => RustCheckHead, 'tree' => RustCheckTree, 'git_dir' => '/elsewhere/.git']]],
]);

it('passes a Project without a check command on the snapshots alone', function (): void {
    $operation = ($this->check)(['launch-project' => null, 'observe-project' => null, 'output' => null], command: null);

    $result = app(RustTaskCheck::class)->outcome($operation)['result'];

    expect($result['outcome'])->toBe('passed')->and($result['output'])->toBe('Task check PASSED');
});

it('keeps the stored output within 16 KiB, the oldest lines giving way and the outcome line last', function (): void {
    $output = RustTaskCheck::output(str_repeat("é line\n", 4000), 'Task check FAILED');

    expect(strlen($output))->toBeLessThanOrEqual(16384)
        ->and($output)->toEndWith("é line\nTask check FAILED")
        ->and(mb_check_encoding($output, 'UTF-8'))->toBeTrue();
});

it('leaves every shape but a baseline the executor can run to the existing path', function (array $change): void {
    $intent = ['phase' => 'baseline', 'setup' => [], 'deliverables' => [], 'check_name' => null, 'check_id' => 9, 'command' => 'composer test',
        'node_id' => 1, 'workspace' => ['runtime' => ['project' => 'copies', 'name' => 'copy-1']], ...$change];

    expect(app(RustTaskCheck::class)->plan($intent))->toBeNull();
})->with([
    'handoff' => [['phase' => 'handoff']],
    'setup' => [['setup' => [['name' => 'install', 'command' => 'true', 'timeout_seconds' => 60]]]],
    'deliverables' => [['deliverables' => [['id' => 'a', 'type' => 'command', 'command' => 'true']]]],
    'command over 32 KiB' => [['command' => str_repeat('a', 32769)]],
    'command with a NUL' => [['command' => "composer\0test"]],
]);

it('names one private scratch and unit per check, and passes exactly the check environment', function (): void {
    $token = RustTaskCheck::token(9);

    expect($token)->toMatch('/\A[0-9a-f]{32}\z/')->and(RustTaskCheck::token(10))->not->toBe($token)
        ->and(RustTaskCheck::scratch($token))->toBe('/tmp/orbit-task-check-'.$token)
        ->and(RustTaskCheck::environment(13714))->toMatchArray(['ORBIT_CHECK_PROCESSES' => '1', 'PATH' => '/usr/local/bin:/usr/bin:/bin',
            'INERTIA_SSR_PORT' => '13714', 'INERTIA_SSR_URL' => 'http://127.0.0.1:13714'])
        ->and(RustTaskCheck::environment(null))->not->toHaveKey('INERTIA_SSR_PORT');
});
