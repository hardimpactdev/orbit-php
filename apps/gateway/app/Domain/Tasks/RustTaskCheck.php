<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use RuntimeException;

/**
 * The baseline check of a task copy on the Node's executor (docs/reference/tasks.md#task-checks). It runs the Project check
 * command as the copy's `agent` in its own transient unit, with the check environment and its output in the check's private
 * scratch, and reads the work tree before and after through a private index. Only the redacted output tail and the receipt's
 * validated part table reach the Gateway. Any other check shape returns null and runs as before.
 */
final readonly class RustTaskCheck
{
    /** The longest a Project command runs, as the guest phase bounded it. */
    private const int ProjectSeconds = 3600;

    /** The longest stored output, as `check.ts` bounded it. */
    private const int OutputBytes = 16384;

    private const array Actions = [
        'incus.instance.read', 'account.read', 'git.worktree.snapshot', 'guest.path.clear', 'guest.receipt.read',
        'guest.output.read', 'systemd.guest_service.start', 'systemd.guest_service.observe', 'systemd.guest_service.read',
        'systemd.guest_service.stop',
    ];

    private const array Features = ['systemd.guest_service.environment'];

    /** What a handoff check adds: the base merge, the candidate commit and its pin. */
    private const array HandoffActions = ['git.merge', 'git.commit', 'git.ref.ensure'];

    /** What `fails_on_base` and long commands add: the start tree, the staged base folder and the script file. */
    private const array BaseActions = ['git.tree.export', 'guest.dir.stage', 'guest.file.write'];

    /** The longest a `fails_on_base` run on the start tree takes, as Swamp's guest phase bounded it. */
    private const int BaseSeconds = 600;

    /** The refs that record each check's candidate commit, as Swamp's commit-ref phase names them. */
    public const string CandidateRefs = 'refs/orbit/check-operations/';

    /** Orbit's author and committer of a candidate commit. */
    private const array Identity = ['name' => 'Orbit', 'email' => 'orbit@users.noreply.github.com'];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array<string,mixed> $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(array $intent): ?array
    {
        $command = $intent['command'];
        if ($intent['phase'] !== TaskCheckKind::Baseline->value || $intent['setup'] !== [] || $intent['deliverables'] !== []
            || $intent['check_name'] !== null || ! is_int($intent['check_id']) || ! self::command($command, true)) {
            return null;
        }
        // A long or multi-line command runs from a file the account writes in the scratch.
        $long = is_string($command) && ! self::line($command);
        $node = $intent['node_id'];
        $workspace = $intent['workspace'];
        if (! is_int($node) || ! is_array($workspace) || ! is_array($runtime = $workspace['runtime'] ?? null)) {
            return null;
        }
        if (! $this->plans->available('tasks.check', $node, $long ? [...self::Actions, 'guest.file.write'] : self::Actions,
            [...self::Features, ...TaskSyncEngineFlow::GuestFeatures], owned: true)) {
            return null;
        }
        $facts = $this->plans->read($node, [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
        ]);
        if ($facts === null) {
            return null;
        }
        $config = $facts['runtime']['config'] ?? null;
        $generation = is_array($config) ? ($config['volatile.uuid'] ?? null) : null;
        $uid = $facts['account']['uid'] ?? null;
        $gid = $facts['account']['gid'] ?? null;
        if (($facts['runtime']['status'] ?? null) !== 'Running' || ! is_string($generation)
            || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $generation) !== 1
            || ! is_int($uid) || $uid < 1000 || ! is_int($gid) || $gid < 1000) {
            return null;
        }
        $token = self::token($intent['check_id']);
        $scratch = self::scratch($token);
        $at = ['instance' => $runtime];
        $agent = ['at' => $at, 'uid' => $uid, 'gid' => $gid];
        $git = ['worktree' => TaskInstanceWorkspace::Root, 'at' => [...$at, 'user' => 'agent']];
        $clear = static fn (string $path, array $more = []): array => ['action' => 'guest.path.clear', 'input' => [...$agent, 'path' => $path, ...$more], 'receipt_expect' => (object) []];
        $observe = static fn (string $action, array $input): array => ['action' => $action, 'input' => $input, 'observe' => true];
        $receipt = self::receipt();
        $steps = [
            // A resumed check starts again: this folder holds only this admitted check's scratch.
            'scratch-reset' => $clear($scratch, ['then' => 'directory']),
            // The work as the implementer handed it off, before any command runs.
            'handed' => $observe('git.worktree.snapshot', $git),
            // Only this run's receipt counts.
            'receipt-before' => $clear($receipt),
        ];
        $service = [...$runtime, 'generation' => $generation, 'token' => $token, 'unit' => 'tc-p-'.$token.'.service'];
        $invocation = static fn (string $step): array => ['step' => $step, 'field' => 'invocation', 'target' => 'invocation'];
        if ($long) {
            $steps['script-project'] = ['action' => 'guest.file.write', 'receipt_expect' => (object) [], 'input' => [
                ...$agent, 'folder' => $scratch, 'name' => 'project.sh', 'content' => ['blob' => ['content' => $command]]]];
        }
        if ($command !== null) {
            $steps += [
                'launch-project' => ['action' => 'systemd.guest_service.start', 'receipt_expect' => (object) [], 'input' => [
                    'service' => $service, 'uid' => $uid, 'gid' => $gid, 'directory' => TaskInstanceWorkspace::Root,
                    // The agent's own shell opens the output file, never systemd as root; stdin is empty. The output path and the
                    // command, or its file, are positional arguments of the constant script.
                    'argv' => $long
                        ? ['/bin/bash', '-c', 'exec >"$0" 2>&1 </dev/null; exec /bin/bash -l "$1"', $scratch.'/project.out', $scratch.'/project.sh']
                        : ['/bin/bash', '-c', 'exec >"$0" 2>&1 </dev/null; exec /bin/bash -lc "$1"', $scratch.'/project.out', $command],
                    'seconds' => self::ProjectSeconds, 'environment' => self::environment($intent['ssr_port'] ?? null),
                ]],
                'observe-project' => [...$observe('systemd.guest_service.observe', ['service' => $service, 'wait_seconds' => 0]),
                    'input_from' => $invocation('launch-project'),
                    'poll_while' => ['expect' => (object) [], 'expect_one_of' => ['state' => ['running']]],
                    'budget_ms' => (self::ProjectSeconds + 120) * 1000],
                'remove-project' => ['action' => 'systemd.guest_service.stop', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                    'input_from' => $invocation('launch-project'), 'cleanup_after' => 'launch-project'],
            ];
        }
        $steps += [
            'receipt' => $observe('guest.receipt.read', [...$agent, 'path' => $receipt]),
            'receipt-after' => $clear($receipt),
            'before' => $observe('git.worktree.snapshot', $git),
            'after' => [...$observe('git.worktree.snapshot', $git), 'input_from' => ['step' => 'before', 'field' => 'tree', 'target' => 'diff_from']],
        ];
        if ($command !== null) {
            $steps['output'] = $observe('guest.output.read', [...$agent, 'path' => $scratch.'/project.out']);
            // A cancel or failure after an ambiguous start: find the unit by its name and stop it.
            $steps['recover-project'] = ['action' => 'systemd.guest_service.read', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                'cleanup_after' => 'scratch-reset', 'only_before' => 'remove-project'];
            $steps['remove-recovered-project'] = ['action' => 'systemd.guest_service.stop', 'input' => ['service' => $service], 'receipt_expect' => (object) [],
                'input_from' => $invocation('recover-project'), 'cleanup_after' => 'recover-project', 'only_before' => 'remove-project',
                'when' => ['step' => 'recover-project', 'expect' => (object) [], 'expect_one_of' => ['state' => ['finished', 'running', 'failed']]]];
        }
        $steps['scratch-clear'] = [...$clear($scratch), 'cleanup_after' => 'scratch-reset'];

        return $steps;
    }

    /**
     * Whether a handoff check of a copy runs on the executor (`tasks.check.r2`): its base comes from a child `tasks.sync`, and the
     * planner merges it, runs the Project command and each command deliverable (a `fails_on_base` one first on the start tree),
     * decides, and commits and pins only a passed check. A handoff without a base (no GitHub repository or default branch) binds at
     * admission and checks the tree as it is. Setup steps and hosted CI never reach a copy's check.
     *
     * @param  array<string,mixed>  $intent
     */
    public function handoffSupported(array $intent): bool
    {
        if ($intent['phase'] !== TaskCheckKind::Handoff->value || $intent['setup'] !== [] || $intent['check_name'] !== null
            || ! is_int($intent['check_id']) || ! self::command($intent['command'], true)) {
            return false;
        }
        if (! is_array($intent['deliverables'])) {
            return false;
        }
        foreach ($intent['deliverables'] as $item) {
            if (! is_array($item) || (($item['type'] ?? null) === 'command'
                && ! self::command($item['command'] ?? null, false))) {
                return false;
            }
        }
        $node = $intent['node_id'];

        return is_int($node) && $this->plans->available('tasks.check', $node, [...self::Actions, ...self::HandoffActions, ...self::BaseActions],
            [...self::Features, ...TaskSyncEngineFlow::GuestFeatures], owned: true, revision: 2);
    }

    /**
     * The handoff planner's input, once the check's base sync ended: the copy's identity and account, one unit per command, the
     * check environment, the identity and messages of the commits, and whether the base merges (`base: merged`).
     *
     * @param  array<string,mixed>  $intent
     * @return array<string,mixed>|null
     */
    public function handoff(array $intent, int $operation): ?array
    {
        if (! $this->handoffSupported($intent)) {
            return null;
        }
        $runtime = ValidatedData::object(ValidatedData::object($intent['workspace'])['runtime'] ?? null);
        if (($facts = $this->facts($intent['node_id'], $runtime)) === null) {
            return null;
        }
        [$generation, $uid, $gid] = $facts;
        $check = ValidatedData::integer($intent['check_id']);
        $deliverables = is_array($intent['deliverables']) ? array_values($intent['deliverables']) : [];
        $units = ['project' => self::unit($check, 'p')];
        foreach ($deliverables as $index => $item) {
            if (is_array($item) && ($item['type'] ?? null) === 'command') {
                $units['d'.$index] = self::unit($check, 'd'.$index);
                if (($item['fails_on_base'] ?? false) === true) {
                    $units['b'.$index] = self::unit($check, 'b'.$index);
                }
            }
        }
        $base = is_array($intent['copy_base'] ?? null) ? $intent['copy_base'] : null;
        $branch = $base === null ? '' : ValidatedData::string($base['default_branch'] ?? null);

        return [
            'at' => ['instance' => $runtime], 'git_at' => ['instance' => $runtime, 'user' => 'agent'], 'uid' => $uid, 'gid' => $gid,
            'root' => TaskInstanceWorkspace::Root, 'scratch' => self::scratch(self::token($check)), 'receipt' => self::receipt(),
            'service' => [...$runtime, 'generation' => $generation], 'units' => $units,
            'environment' => self::environment($intent['ssr_port'] ?? null), 'seconds' => self::ProjectSeconds,
            'command' => $intent['command'], 'deliverables' => $deliverables,
            'identity' => self::Identity, 'message' => $intent['message'],
            'merge_message' => 'Merge '.$branch.' %(default_commit) before the check',
            'default_ref' => 'refs/remotes/origin/'.$branch, 'start' => is_string($intent['base']) ? $intent['base'] : '',
            'recorded_prefix' => self::CandidateRefs, 'pin_ref' => self::CandidateRefs.$operation,
            'handoff_gate' => $intent['handoff_gate'] === true, 'merge' => ($intent['base_state'] ?? null) === 'merged',
            'base_seconds' => self::BaseSeconds,
        ];
    }

    /** @return array{token: string, unit: string} */
    private static function unit(int $check, string $suffix): array
    {
        $token = substr(hash('sha256', 'tasks.check:'.$check.':'.$suffix), 0, 32);

        return ['token' => $token, 'unit' => 'tc-'.$suffix.'-'.$token.'.service'];
    }

    /** A command that fits one argument: at most 1,024 bytes and one line. */
    private static function line(string $command): bool
    {
        return strlen($command) <= 1024 && preg_match('/[\r\n\0]/', $command) !== 1;
    }

    /** A command the executor runs: non-empty, at most 32 KiB, no NUL; a long or multi-line one through its script file. */
    private static function command(mixed $command, bool $nullable): bool
    {
        return ($nullable && $command === null) || (is_string($command) && $command !== '' && strlen($command) <= 32768 && ! str_contains($command, "\0"));
    }

    /**
     * The copy's generation and `agent` account, read from the Node; null when the copy does not run or the account is not one.
     *
     * @param  array<array-key,mixed>  $runtime
     * @return array{0: string, 1: int, 2: int}|null
     */
    private function facts(mixed $node, array $runtime): ?array
    {
        if (! is_int($node)) {
            return null;
        }
        $facts = $this->plans->read($node, [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
        ]);
        $config = $facts['runtime']['config'] ?? null;
        $generation = is_array($config) ? ($config['volatile.uuid'] ?? null) : null;
        $uid = $facts['account']['uid'] ?? null;
        $gid = $facts['account']['gid'] ?? null;
        if ($facts === null || ($facts['runtime']['status'] ?? null) !== 'Running' || ! is_string($generation)
            || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $generation) !== 1
            || ! is_int($uid) || $uid < 1000 || ! is_int($gid) || $gid < 1000) {
            return null;
        }

        return [$generation, $uid, $gid];
    }

    /** The 32 hex characters that name this check's unit and scratch, from its check row. */
    public static function token(int $check): string
    {
        return substr(hash('sha256', 'tasks.check:'.$check), 0, 32);
    }

    public static function scratch(string $token): string
    {
        return '/tmp/orbit-task-check-'.$token;
    }

    /** The delivery receipt the Project check writes, in the copy's Git folder. */
    public static function receipt(): string
    {
        return TaskInstanceWorkspace::Root.'/.git/orbit-handoff/delivery.json';
    }

    /**
     * Exactly the check environment of every Project command: the agent's own home and login, the fixed path, and the copy's
     * SSR port when it has one.
     *
     * @return array<string,string>
     */
    public static function environment(mixed $ssrPort): array
    {
        $values = ['HOME' => '/home/agent', 'USER' => 'agent', 'LOGNAME' => 'agent', 'PATH' => '/usr/local/bin:/usr/bin:/bin',
            'COMPOSER_NO_INTERACTION' => '1', 'ORBIT_CHECK_PROCESSES' => '1', 'COMPOSER_CACHE_DIR' => '/home/agent/.cache/composer',
            'ORBIT_SEED_PATH' => '', 'ORBIT_SEED_COMMIT' => ''];
        if (is_int($ssrPort)) {
            $values += ['INERTIA_SSR_PORT' => (string) $ssrPort, 'INERTIA_SSR_URL' => 'http://127.0.0.1:'.$ssrPort];
        }

        return $values;
    }

    /** @return array<string,mixed> */
    public function outcome(Operation $operation): array
    {
        $state = data_get($operation->state, 'engine.receipt_outcome');
        $engine = $operation->state['engine'] ?? [];
        if (! is_array($engine) || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $times = (new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times();
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->get()->keyBy('name');
        $receipt = static function (string $name) use ($steps): ?array {
            $value = json_decode($steps->get($name)->output ?? 'null', true, flags: JSON_THROW_ON_ERROR);

            return is_array($value) ? $value : null;
        };
        $status = is_array($state) ? ($state['status'] ?? null) : null;
        if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $base = [
            'group_id' => $operation->target_id, 'subtask' => $operation->input['subtask'],
            'check_id' => $operation->input['check_id'], 'phase' => TaskCheckKind::Baseline->value,
        ];
        if (is_array($operation->input['plan'] ?? null)) {
            $base['phase'] = TaskCheckKind::Handoff->value;

            return $status === 'cancelled'
                ? [...$times, 'status' => 'cancelled', 'result' => [...$base, ...self::baseFields($operation)]]
                : self::handoffOutcome($operation, $times, $base, $status, $state, $receipt);
        }
        if ($status === 'cancelled') {
            return [...$times, 'status' => 'cancelled', 'result' => $base];
        }
        $parts = $receipt('receipt')['parts'] ?? null;
        $failed = static fn (string $code): array => [...$times, 'status' => 'failed', 'result' => [...$base, 'error_code' => $code, 'parts' => $parts]];
        if ($status !== 'succeeded') {
            return $failed(data_get($state, 'timed_out') === true ? 'operation.timed_out' : 'tasks.repository_execution_unknown');
        }
        $handed = self::snapshot($receipt('handed'));
        $before = self::snapshot($receipt('before'));
        $after = self::snapshot($receipt('after'));
        $hasCommand = $operation->input['command'] !== null;
        $observed = $receipt('observe-project');
        $output = $receipt('output');
        if ($handed === null || $before === null || $after === null) {
            return $failed('tasks.repository_execution_unknown');
        }
        if ($hasCommand) {
            $launched = $receipt('launch-project')['invocation'] ?? null;
            if (! is_string($launched) || ($observed['invocation'] ?? null) !== $launched || ! in_array($observed['state'] ?? null, ['finished', 'failed'], true)
                || ($output['state'] ?? null) !== 'present' || ! is_string($output['output'] ?? null)) {
                return $failed('tasks.repository_execution_unknown');
            }
            // A timeout, signal or out-of-memory kill has no exit code: the phase failed, keeping the part table so far.
            if (! is_int($observed['exit_code'] ?? null)) {
                return $failed('tasks.workspace_phase_failed');
            }
        }
        $exit = $hasCommand ? $observed['exit_code'] : 0;
        $changed = $before['head'] !== $after['head'] || $before['tree'] !== $after['tree'];
        $outcome = $changed ? 'changed' : ($exit === 0 ? 'passed' : 'failed');
        $line = match ($outcome) {
            'passed' => 'Task check PASSED',
            'changed' => 'Task check CHANGED',
            default => 'Task check FAILED',
        };
        $project = $hasCommand ? $output['output'] : '';

        return [...$times, 'status' => 'succeeded', 'result' => [...$base,
            'outcome' => $outcome, 'exit_code' => $exit, 'output' => self::output($project, $line),
            'head_before' => $before['head'], 'tree_before' => $before['tree'], 'head' => $after['head'], 'tree' => $after['tree'],
            'changed_paths' => $after['changed'],
            'failed_step' => null, 'evidence' => null, 'commit' => null, 'ci' => null, 'deliverables' => [],
            'subtask_start_commit' => $operation->input['base'] ?: $handed['head'], 'parts' => $parts,
            'handed_off_head' => $handed['head'], 'handed_off_tree' => $handed['tree'],
        ]];
    }

    /**
     * The handoff check's result, projected from the decision its planner recorded (`engine.receipt_result`): PHP never decides
     * pass again. It adds the stored output, the command tails, the part table and the base fields.
     *
     * @param  array<string,mixed>  $times
     * @param  array<string,mixed>  $base
     * @param  array<array-key,mixed>  $state
     * @param  callable(string): (array<array-key,mixed>|null)  $receipt
     * @return array<string,mixed>
     */
    private static function handoffOutcome(Operation $operation, array $times, array $base, string $status, array $state, callable $receipt): array
    {
        $decision = data_get($operation->state, 'engine.receipt_result');
        $decision = is_array($decision) ? $decision : [];
        $parts = $receipt('receipt')['parts'] ?? null;
        $fields = [...$base, ...self::baseFields($operation), 'parts' => $parts];
        if ($status !== 'succeeded' || is_string($decision['error_code'] ?? null)) {
            $code = is_string($decision['error_code'] ?? null) ? $decision['error_code']
                : (data_get($state, 'timed_out') === true ? 'operation.timed_out' : 'tasks.repository_execution_unknown');
            $known = array_intersect_key($decision, array_flip(['conflicting_paths', 'conflicting_more', 'default_commit', 'handed_off_head', 'handed_off_tree']));

            return [...$times, 'status' => 'failed', 'result' => [...$fields, ...$known, 'error_code' => $code]];
        }
        $tail = static fn (string $unit): string => is_string($output = $receipt('output-'.$unit)['output'] ?? null) ? $output : '';
        $evidence = is_array($decision['evidence'] ?? null) ? $decision['evidence'] : null;
        $commands = [];
        $baseRuns = [];
        foreach (is_array($evidence['commands'] ?? null) ? $evidence['commands'] : [] as $id => $run) {
            if (is_array($run) && is_int($run['exit_code'] ?? null) && is_string($run['unit'] ?? null)) {
                $commands[(string) $id] = ['exit_code' => $run['exit_code'], 'output' => $tail($run['unit'])];
                if (is_string($run['base_unit'] ?? null)) {
                    $baseRuns[(string) $id] = ['base_started' => $run['base_started'] === true, 'base_exit_code' => is_int($run['base_exit_code'] ?? null) ? $run['base_exit_code'] : null,
                        'base_output' => $tail($run['base_unit'])];
                }
            }
        }
        $deliverables = [];
        foreach (is_array($decision['deliverables'] ?? null) ? $decision['deliverables'] : [] as $item) {
            if (is_array($item) && is_string($item['id'] ?? null) && is_string($item['outcome'] ?? null)) {
                $deliverables[] = ['id' => $item['id'], 'outcome' => $item['outcome'],
                    'failures' => array_values(array_filter(is_array($item['failures'] ?? null) ? $item['failures'] : [], 'is_string'))];
            }
        }
        $failed = array_values(array_filter(is_array($decision['failed_deliverables'] ?? null) ? $decision['failed_deliverables'] : [], 'is_string'));
        $outcome = is_string($decision['outcome'] ?? null) ? $decision['outcome'] : 'failed';
        $cause = $failed === [] ? '' : 'deliverable'.(count($failed) > 1 ? 's ' : ' ').implode(', ', $failed).' did not pass';
        // The evidence keeps each command's exit and output, and for `fails_on_base` its run on the start tree, as Swamp's did.
        $runs = [];
        foreach ($commands as $id => $run) {
            $runs[$id] = [...$run, ...($baseRuns[$id] ?? [])];
        }
        $evidence = $evidence === null ? null : [...$evidence, 'commands' => $runs];

        return [...$times, 'status' => 'succeeded', 'result' => [...$fields,
            'outcome' => $outcome, 'exit_code' => $decision['exit_code'] ?? null,
            'output' => self::checkOutput($operation->input['command'] !== null ? $tail('project') : '', $deliverables, $commands, self::outcomeLine($outcome, $cause)),
            'head_before' => $decision['head_before'] ?? null, 'tree_before' => $decision['tree_before'] ?? null,
            'head' => $decision['head'] ?? null, 'tree' => $decision['tree'] ?? null, 'changed_paths' => $decision['changed_paths'] ?? [],
            'failed_step' => null, 'evidence' => $evidence, 'deliverables' => $deliverables,
            'commit' => $decision['commit'] ?? null, 'merge' => $decision['merge'] ?? null, 'ci' => null,
            'subtask_start_commit' => $operation->input['base'] ?: ($decision['handed_off_head'] ?? null),
            'handed_off_head' => $decision['handed_off_head'] ?? null, 'handed_off_tree' => $decision['handed_off_tree'] ?? null,
        ]];
    }

    /** @return array<string,mixed> */
    private static function baseFields(Operation $operation): array
    {
        return array_filter(['base' => $operation->input['base_state'] ?? null, 'base_reason' => $operation->input['base_reason'] ?? null,
            'base_operation_id' => $operation->result['base_operation_id'] ?? null], static fn ($value): bool => $value !== null);
    }

    /** The line that ends every check output; it states the outcome (`check.ts` `outcomeLine`). */
    public static function outcomeLine(string $outcome, string $cause = ''): string
    {
        return match ($outcome) {
            'passed' => 'Task check PASSED',
            'changed' => 'Task check CHANGED',
            default => 'Task check FAILED'.($cause === '' ? '' : ': '.$cause),
        };
    }

    /**
     * The stored output (`check.ts` `checkOutput`): the Project tail, a `Deliverables` block with each deliverable's outcome, its
     * exit code, its failures and, for a failed command, its last lines (1 KiB), then the outcome line, within 16 KiB. A block too
     * large drops the tails, then its oldest lines.
     *
     * @param  list<array{id:string,outcome:string,failures:list<string>}>  $deliverables
     * @param  array<string,array{exit_code:int,output:string}>  $commands
     */
    public static function checkOutput(string $project, array $deliverables, array $commands, string $line, bool $tails = true): string
    {
        $block = $deliverables === [] ? [] : ['Deliverables'];
        foreach ($deliverables as $item) {
            $id = $item['id'];
            $run = $commands[$id] ?? null;
            $block[] = '  '.$id.': '.$item['outcome'].($run === null ? '' : ', exit '.$run['exit_code']);
            foreach ($item['failures'] as $failure) {
                $block[] = '    '.$failure;
            }
            $rows = array_values(array_filter(explode("\n", self::tailBytes(rtrim($run['output'] ?? ''), 1024)),
                static fn (string $row, int $index): bool => $index > 0 || $row !== '', ARRAY_FILTER_USE_BOTH));
            if ($tails && $item['outcome'] === 'failed' && ($run['exit_code'] ?? 0) !== 0 && $rows !== []) {
                $block[] = '    Last lines of '.$id.':';
                foreach ($rows as $row) {
                    $block[] = '      '.$row;
                }
            }
        }
        $end = implode("\n", [...$block, $line]);
        $head = $project !== '' && ! str_ends_with($project, "\n") ? $project."\n" : $project;
        if (strlen($end) >= self::OutputBytes) {
            return $tails ? self::checkOutput($project, $deliverables, $commands, $line, false) : self::tailBytes($end, self::OutputBytes);
        }

        return self::tailBytes($head, self::OutputBytes - strlen($end)).$end;
    }

    /** The last `limit` bytes of `text`, cut at a character boundary. */
    private static function tailBytes(string $text, int $limit): string
    {
        if (strlen($text) <= $limit) {
            return $text;
        }
        $text = substr($text, -max($limit, 0));
        while ($text !== '' && (ord($text[0]) & 0xC0) === 0x80) {
            $text = substr($text, 1);
        }

        return $text;
    }

    /** The stored output: the redacted Project tail, its older lines giving way, then the outcome line, within 16 KiB. */
    public static function output(string $project, string $line): string
    {
        $head = $project !== '' && ! str_ends_with($project, "\n") ? $project."\n" : $project;
        $room = self::OutputBytes - strlen($line);
        if (strlen($head) > $room) {
            $head = substr($head, -$room);
            // Cut at a character boundary, as `tailBytes` does.
            while ($head !== '' && (ord($head[0]) & 0xC0) === 0x80) {
                $head = substr($head, 1);
            }
        }

        return $head.$line;
    }

    /**
     * A snapshot of the copy's own work tree, with the paths it names as changed; null for anything else.
     *
     * @param  array<array-key,mixed>|null  $snapshot
     * @return array{head: string, tree: string, changed: list<string>}|null
     */
    private static function snapshot(?array $snapshot): ?array
    {
        $head = $snapshot['head'] ?? null;
        $tree = $snapshot['tree'] ?? null;
        if (! is_string($head) || ! is_string($tree) || ! self::oid($head) || ! self::oid($tree)
            || ($snapshot['git_dir'] ?? null) !== TaskInstanceWorkspace::Root.'/.git') {
            return null;
        }
        $changed = [];
        foreach (is_array($snapshot['changed'] ?? null) ? $snapshot['changed'] : [] as $row) {
            if (is_array($row) && is_string($row['path'] ?? null)) {
                $changed[] = $row['path'];
            }
        }

        return ['head' => $head, 'tree' => $tree, 'changed' => $changed];
    }

    private static function oid(mixed $value): bool
    {
        return is_string($value) && preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/D', $value) === 1;
    }
}
