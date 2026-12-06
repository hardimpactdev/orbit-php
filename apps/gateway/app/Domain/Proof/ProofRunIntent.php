<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\StartOperationAction;
use App\Actions\Tasks\CreateTaskGroupAction;
use App\Data\Tasks\CreateTaskGroupData;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubComparisonStatus;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskCapacityException;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Domain\Tasks\TaskStart;
use App\Domain\Tasks\TaskVmRemoved;
use App\Domain\Tasks\TaskWait;
use App\Jobs\Proof\AdmitProofRun;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Contracts\Bus\Dispatcher;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Throwable;

/**
 * Admits `proof:run`: the request records the proof; the job checks that the commit is trusted, selects the cases from the diff and the
 * selection list of the commit. A proof Project whose tasks run as copies proves in copies of its default: one in each free CI place on
 * every CI Node, balanced by measured time, each started only after the trust check (docs/cli/proof/run.mdx#the-run). A proof Project whose tasks
 * do not run as copies is refused with the error of the removed task VM runtime. The Gateway reads GitHub and fetches no code; the Swamp
 * parent `operation-proof-run-copy` of each run does the work. See docs/cli/proof/run.mmd.
 */
final readonly class ProofRunIntent
{
    /** The total admission budget, including capacity waits. */
    public const int WaitSeconds = 7200;

    public const int RetrySeconds = 20;

    /**
     * How long a queued admission job usually waits for a worker. The tasks queue alerts on a 60 s wait (config/horizon.php). A job may
     * wait longer, for example while a release drains the workers, so a missed deadline only makes the watchdog look for the job.
     */
    public const int PickupSeconds = 300;

    /**
     * The state key that holds the Unix time by which the admission writes again. Past it, the watchdog ends the proof only when the
     * queue holds no admission job of it ({@see ProofAdmissionJobs}).
     */
    public const string DeadlineKey = 'admission_deadline';

    /**
     * The state flag of a proof recorded under the deadline rule. Only such a proof gets a deadline; a proof that an older Gateway
     * recorded keeps the two-hour rule of ProofRunWatch::AdmissionSeconds for its whole life, whichever worker takes it.
     */
    public const string DeadlinePolicyKey = 'admission_deadline_policy';

    /**
     * The idempotency key of a pull request's CI proof, as bin/ci-proof-run sends it: `ci-proof.pr-<number>.<run>.<attempt>`. Group 1 is
     * the pull request. A manual proof, a manual CI dispatch and a proof of any other ref have no such key.
     */
    public const string PullRequestKey = '/\Aci-proof\.pr-([1-9][0-9]{0,9})\./D';

    /** The state key that names the newer proof of the same pull request that cancelled this one. */
    public const string SupersededByKey = 'superseded_by';

    public function __construct(private ProofCommitTrust $trust, private ProofCommitSource $source, private ProofSettings $settings,
        private OperationIdempotency $idempotency, private OperationStore $store, private ProofGroup $groups, private ProofBatchPlan $plan) {}

    /**
     * Records the proof and queues its admission, then answers. The request does one insert; the checks of the commit, the reads of GitHub,
     * the groups and copies and the hand-over to Swamp run in the job {@see AdmitProofRun}, which a release drains with the queue workers
     * (docs/cli/proof/run.mmd). The outcome of a refused or failed admission is on the proof Operation, with its code and message.
     */
    public function start(string $commit, bool $all, string $caller, ?string $requestId, bool $reportOnly = false, ?Node $authenticatedCaller = null, ?string $base = null): Operation
    {
        if (($existing = $this->idempotency->replay(OperationKinds::ProofRun)) !== null) {
            return $existing;
        }
        $swamp = Node::query()->where('status', LifecycleStatus::Active)->whereHas('roles', static fn ($roles) => $roles
            ->where('role', RoleName::Swamp)->where('status', LifecycleStatus::Active))->first()
            ?? throw new ResourceOperationException('proof.swamp_unavailable', 'No active Swamp Node can run a proof.', 503);
        // The proof the CLI follows closes once, when the last of its runs has ended. Each run is an Operation of its own on its own task group.
        $proof = $this->store->create(OperationKinds::ProofRun, 'node', $swamp->id, $swamp->id,
            ['commit' => $commit, 'all' => $all, 'report_only' => $reportOnly, ...($base === null ? [] : ['base' => $base]),
                'caller_node_id' => $authenticatedCaller?->id,
                'ci_pool' => $authenticatedCaller?->status === LifecycleStatus::Active && $authenticatedCaller->roles()
                    ->where('role', RoleName::CiRunner)->where('status', LifecycleStatus::Active)->exists(),
                'runs' => []], $caller, $requestId);
        $this->store->change($proof, ['status' => OperationStatus::Running,
            'state' => [...self::withDeadline([...($proof->state ?? []), self::DeadlinePolicyKey => true], self::PickupSeconds), ProofAdmissionJobs::IdentityKey => ProofAdmissionJobs::identity()]]);
        try {
            app(Dispatcher::class)->dispatch(new AdmitProofRun($proof->id));
        } catch (Throwable $exception) {
            // The queue refused the job: end the proof with a code instead of leaving it for the watchdog.
            report($exception);
            $this->fail($proof, 'proof.queue_unavailable', 'The Gateway could not queue the admission of the proof. Run it again.', []);
        }

        return $proof->refresh();
    }

    /** The admission of a proof, in a queue job: it checks the commit, selects the cases and records and hands over one run for each. */
    public function admit(int $proofId): void
    {
        $proof = Operation::query()->find($proofId);
        if (! $proof instanceof Operation || $proof->kind !== OperationKinds::ProofRun || ! in_array($proof->status, [OperationStatus::Running, OperationStatus::Waiting], true) || $proof->input['runs'] !== []) {
            return;
        }
        // A worker took the job: the pass writes again (a wait, its runs or its end) within the job's timeout, or the worker stopped.
        if (! $this->whileOpen($proof->id, fn (Operation $current) => $current->input['runs'] !== [] ? null
            : (self::enrolled($current) ? $this->store->change($current, ['state' => self::withDeadline($current->state, AdmitProofRun::TimeoutSeconds + 60)]) : null))) {
            return;
        }
        $proof->refresh();
        $input = ValidatedData::object($proof->input);
        $commit = ValidatedData::string($input['commit']);
        $uncovered = [];
        $waitStep = ProofCopies::WaitStep;
        try {
            if (array_key_exists('batches', $input)) {
                // A retry after a wait for a place: the first pass checked the commit, selected the cases and planned the batches, and
                // recorded them, so a retry reads GitHub no more and keeps that selection (docs/cli/proof/run.mmd).
                $intent = $input;
                $uncovered = self::storedUncovered($input['uncovered'] ?? null);
                $batches = ProofBatchPlan::stored($input['batches']);
                $this->assertExecutionEnabled();
            } else {
                $this->trust->assert($commit);
                $this->supersedeOlder($proof);
                $selection = $this->select($commit, ($input['all'] ?? false) === true, isset($input['base']) ? ValidatedData::string($input['base']) : null);
                $uncovered = $selection->uncovered;
                $intent = [...$input, 'everything_because' => $selection->everythingBecause, 'cases' => $selection->cases, 'selected_commands' => array_values(array_unique(array_column($selection->cases, 'command'))), 'uncovered' => $selection->uncovered];
                // A proof that was cancelled or ended as lost while the job read GitHub stays as it is.
                if (! $this->whileOpen($proof->id, fn (Operation $current) => $current->input['runs'] !== [] ? null : $this->store->change($current, ['input' => $intent]))) {
                    return;
                }
                if ($selection->nothingToProve()) {
                    $this->whileOpen($proof->id, fn (Operation $current) => ValidatedData::object($current->input)['runs'] !== [] ? null : $this->store->change($current, ['status' => OperationStatus::Succeeded, 'finished_at' => now(), 'result' => [
                        'commit' => $commit, 'outcome' => 'nothing_to_prove', 'reason' => 'proof.nothing_to_prove', 'cases' => [],
                        'uncovered' => $selection->uncovered, 'receipt_url' => null,
                    ]]));

                    return;
                }
                $this->assertExecutionEnabled();
                // Record all children together, after the trust check above: only then may a copy, which holds the nested fleet's Club key, be made.
                $batches = $this->plan->read($commit, $selection->cases);
                $intent = [...$intent, 'batches' => $batches];
                if (! $this->whileOpen($proof->id, fn (Operation $current) => $current->input['runs'] !== [] ? null : $this->store->change($current, ['input' => $intent]))) {
                    return;
                }
            }
            // A missing proof Project has no default to copy either: the same refusal names what to do.
            $project = Project::query()->find($this->settings->projectId());
            if (! $project instanceof Project || ! ProofCopies::runs($project)) {
                throw TaskVmRemoved::refusal();
            }
            $this->admitCopies($proof, $commit, $intent, $batches, $project, $waitStep);
        } catch (Throwable $exception) {
            if ($exception instanceof TaskCapacityException && $this->waitForRoom($proof, $exception->getMessage(), $waitStep)) {
                return;
            }
            if ($exception instanceof TaskCapacityException) {
                $exception = new ResourceOperationException('proof.capacity_timeout', 'No proof place became free within the two-hour admission budget.', 409);
            }
            $this->fail($proof, $exception instanceof ResourceOperationException ? $exception->errorCode : ProofCommandProjection::RunFailed,
                $exception instanceof ResourceOperationException ? $exception->getMessage() : 'The Gateway could not admit the proof.', $uncovered);
            if (! $exception instanceof ResourceOperationException) {
                report($exception);
            }
        }
    }

    /**
     * Cancels the older open CI proofs of the same pull request once this one passed its trust check: their commits are no longer the
     * head, and GitHub cancelled their jobs, but a job that dies without telling the Gateway leaves its proof holding or queueing for
     * the proof place. Only a CI pool proof keyed for a pull request supersedes, and only another such proof of that pull request at
     * another commit; a manual proof, a merge queue proof and a proof of another pull request stay as they are. The cancel is the one of
     * `operation:cancel`: it ends the proof at once and cancels the groups of its runs, which frees their places.
     */
    private function supersedeOlder(Operation $proof): void
    {
        $pullRequest = self::pullRequest($proof);
        if ($pullRequest === null) {
            return;
        }
        $older = Operation::query()->where('kind', OperationKinds::ProofRun)->where('id', '<', $proof->id)
            ->whereNotIn('status', OperationStatus::terminalValues())->where('idempotency_key', 'like', 'ci-proof.pr-'.$pullRequest.'.%')->orderBy('id')->get();
        foreach ($older as $candidate) {
            if (self::pullRequest($candidate) !== $pullRequest || ($candidate->input['commit'] ?? null) === ($proof->input['commit'] ?? null)) {
                continue;
            }
            try {
                if ($this->whileOpen($candidate->id, fn (Operation $current) => $this->store->change($current, ['state' => [...($current->state ?? []), self::SupersededByKey => $proof->id]]))) {
                    app(CancelOperationAction::class)->execute($candidate);
                    Log::info('proof.superseded', ['operation_id' => $candidate->id, 'superseded_by' => $proof->id, 'pull_request' => $pullRequest]);
                }
            } catch (Throwable $exception) {
                // The newer proof goes on either way: an older one it could not cancel still ends by its own budget.
                report($exception);
            }
        }
    }

    /** The pull request of a CI pool proof keyed for one, else null. */
    private static function pullRequest(Operation $proof): ?int
    {
        if (($proof->input['ci_pool'] ?? false) !== true || ! is_string($proof->idempotency_key) || preg_match(self::PullRequestKey, $proof->idempotency_key, $match) !== 1) {
            return null;
        }

        return (int) $match[1];
    }

    /**
     * The proof, locked, when its admission may go on; null when it already names its runs. It refuses a proof that ended, waits behind
     * the working proof and earlier proofs, and fails at the end of the two-hour budget. Call it in the admission transaction.
     */
    private function openForAdmission(Operation $proof, string &$waitStep): ?Operation
    {
        // The watchdog may have ended this proof as lost while the job was slow. Then nothing is admitted, so no run is orphaned.
        // SQLite takes the write lock at BEGIN (transaction_mode IMMEDIATE), so the watchdog sees none of this admission until it commits.
        $current = Operation::query()->lockForUpdate()->find($proof->id);
        if (! $current instanceof Operation || $current->status->terminal()) {
            throw new ResourceOperationException(ProofRunSettlement::AdmissionInterrupted, 'The proof was ended while it was admitted. Run it again.', 409);
        }

        if ($current->input['runs'] !== []) {
            return null;
        }
        if ($current->created_at?->lt(now()->subSeconds(self::WaitSeconds))) {
            throw new ResourceOperationException('proof.capacity_timeout', 'The two-hour admission budget expired before a proof place was claimed.', 409);
        }
        self::waitForWorkingProof($waitStep);
        if (self::waitsForAdmission($proof->id)) {
            throw new TaskCapacityException(TaskWait::Capacity, 'Waiting behind an earlier proof.');
        }

        return $current;
    }

    /**
     * Refuses admission while another proof holds the single proof place, with the step and reason that name it. Call it in a write
     * transaction: a refusal rolls back the stale-child warning of ProofRunSettlement::workingProof().
     */
    private static function waitForWorkingProof(string &$waitStep): void
    {
        if (($working = ProofRunSettlement::workingProof()) !== null) {
            $waitStep = "Waiting for proof Operation {$working->id} to finish.";
            throw new TaskCapacityException(TaskWait::Capacity, $waitStep);
        }
    }

    /**
     * Whether a proof waits for its admission: it is open, names no runs yet and is within its admission budget. With `$before`, only
     * a proof admitted earlier than that one counts. The warm pool makes no new warm copy while one waits (ProofWarmPool::keep).
     */
    public static function waitsForAdmission(?int $before = null): bool
    {
        // Expired parents cannot keep the queue closed if their next retry was lost.
        return Operation::query()->where('kind', OperationKinds::ProofRun)->whereNotIn('status', OperationStatus::terminalValues())
            ->whereNull('cancel_requested_at')->whereJsonLength('input->runs', 0)->when($before !== null, static fn ($query) => $query->where('id', '<', $before))
            ->where('created_at', '>=', now()->subSeconds(self::WaitSeconds))->exists();
    }

    /**
     * The run list commits with the groups. A job that stops after the commit leaves a proof that names its runs.
     *
     * @param  array<string,mixed>  $intent
     * @param  list<array<string,mixed>>  $runs
     * @param  list<array<string,mixed>>  $batches
     */
    private function recordRuns(Operation $proof, Operation $current, array $intent, array $runs, array $batches): void
    {
        $state = $current->state ?? [];
        unset($state['capacity_wait_reason'], $state[self::DeadlineKey]);
        $this->store->change($proof, ['status' => OperationStatus::Running, 'input' => [...$intent, 'runs' => $runs, 'batches' => $batches], 'started_at' => now(), 'current_step' => null, 'state' => $state]);
    }

    /**
     * Admits the runs of a proof in copies, after the trust check: the free CI places on every Node, the shards balanced over them, and
     * for each shard its group, the copy start of that group on the Node of its place and the run, which the Gateway holds until the
     * copy is active (ProofChildStarts). The reads of Prometheus, the default and each Node run before the transaction.
     *
     * @param  array<string,mixed>  $intent
     * @param  list<array{command:string,file:string,batch:string,cases:list<string>,seconds:float}>  $batches
     */
    private function admitCopies(Operation $proof, string $commit, array $intent, array $batches, Project $project, string &$waitStep): void
    {
        $waitStep = ProofCopies::WaitStep;
        $copies = app(ProofCopies::class);
        $placeRead = $copies->read();
        // A proof with no free place or no Node task capacity waits BEFORE fallible source reads; the transaction counts again under the Node lock.
        $initialPlaces = $this->capPlacesByNodeCapacity($copies->places($project, $placeRead));
        if ($initialPlaces === []) {
            // It waits either way. While a proof works, that proof is the wait to report, whatever the place count (docs/cli/proof/run.mmd).
            DB::transaction(static function () use (&$waitStep): void {
                self::waitForWorkingProof($waitStep);
            });
            throw new TaskCapacityException(TaskWait::Capacity, 'Waiting for a free CI place on a CI Node.');
        }
        $candidateNodeIds = array_keys($initialPlaces);
        $read = app(TaskStart::class)->read($project, $candidateNodeIds);
        TaskNodeCapacity::lockAll($candidateNodeIds, function () use ($proof, $commit, $intent, $batches, $project, $read, $placeRead, $copies, &$waitStep): void {
            DB::transaction(function () use ($proof, $commit, $intent, $batches, $project, $read, $placeRead, $copies, &$waitStep): void {
                $current = $this->openForAdmission($proof, $waitStep);
                if ($current === null) {
                    return;
                }
                $waitStep = ProofCopies::WaitStep;
                // Counted again under the lock, on the Nodes whose ID map was read, capped by each Node's tasks-in-motion limit.
                $rawPlaces = array_intersect_key($copies->places($project, $placeRead), $read['hosts']);
                $places = $this->capPlacesByNodeCapacity($rawPlaces);
                if ($places === []) {
                    throw new TaskCapacityException(TaskWait::Capacity, 'Waiting for a free CI place on a CI Node.');
                }
                $shards = ProofBatchPlan::split($batches, array_sum($places));
                // A shard that cannot finish within the longest shard budget waits for more places while more can come.
                if (array_sum($places) < $copies->mostPlaces($project, $placeRead) && array_any($shards, ProofBatchPlan::overBudget(...))) {
                    throw new TaskCapacityException(TaskWait::Capacity, 'Waiting for more free CI places: on '.count($shards).' place(s) a shard would run longer than '.ProofBatchPlan::MaxShardSeconds.' seconds.');
                }
                $nodes = Node::query()->findMany(array_keys($places))->keyBy('id');
                $runs = [];
                foreach (ProofCopies::spread($places, count($shards)) as $index => $nodeId) {
                    $assignments = $shards[$index];
                    $case = $assignments[0];
                    // A warm copy of the Node first: its create has ended. Else a new copy from the Node's seed.
                    $group = app(ProofWarmPool::class)->take($nodeId);
                    if ($group !== null) {
                        // The work of a task with no subtask repeats the task's title and brief (TaskType::Work).
                        $group->update($text = self::groupText($commit, $case['command']));
                        $group->work()->first()?->update($text);
                    }
                    $copy = $group !== null ? Instance::query()->findOrFail($group->taskable_id)
                        : Instance::query()->findOrFail(app(TaskStart::class)->admitRead($group = $this->group($commit, $case['command']), ProofGroup::Trigger, null, $read, $nodes->get($nodeId))->target_id);
                    $stored = ProofBatchPlan::stored($assignments);
                    $run = $this->groups->admit($group, 'proof.command', fn (): Operation => app(StartOperationAction::class)->execute('proof.command', 'task_group', $group->id, $copy->node_id, [
                        'proof_operation_id' => $proof->id, 'commit' => $commit, 'command' => $case['command'], 'file' => $case['file'], 'copy' => true,
                        'assignments' => $stored, 'run_budget_seconds' => ProofBatchPlan::budget($stored),
                        'caller_node_id' => $proof->input['caller_node_id'] ?? null, 'ci_pool' => ($proof->input['ci_pool'] ?? false) === true,
                        'group_id' => $group->id, 'instance_id' => $copy->id, 'node_id' => $copy->node_id,
                    ], ProofGroup::Trigger, null, parent: $current));
                    $runs[] = ['command' => $case['command'], 'file' => $case['file'], 'group_id' => $group->id, 'instance_id' => $copy->id, 'operation_id' => $run->id, 'assignments' => $assignments];
                }
                $this->recordRuns($proof, $current, $intent, $runs, $batches);
            });
        });
    }

    /**
     * @param  array<int, int>  $rawPlaces
     * @return array<int, int>
     */
    private function capPlacesByNodeCapacity(array $rawPlaces): array
    {
        if ($rawPlaces === []) {
            return [];
        }
        $warmTakeable = app(ProofWarmPool::class)->takeable();
        $placeNodes = Node::query()->findMany(array_keys($rawPlaces))->keyBy('id');
        $places = [];
        foreach ($rawPlaces as $nodeId => $slots) {
            $node = $placeNodes->get($nodeId);
            if (! $node instanceof Node) {
                continue;
            }
            $room = max(0, TaskNodeCapacity::limit($node) - TaskNodeCapacity::inMotion($nodeId)) + ($warmTakeable[$nodeId] ?? 0);
            $usable = min($slots, $room);
            if ($usable > 0) {
                $places[$nodeId] = $usable;
            }
        }

        return $places;
    }

    private function assertExecutionEnabled(): void
    {
        if (! $this->settings->executionEnabled()) {
            throw new ResourceOperationException('proof.execution_disabled', 'Proof execution is switched off: the commit is trusted and the cases are selected, but nothing runs.', 409);
        }
    }

    /**
     * The uncovered paths that the first pass recorded with its selection.
     *
     * @return list<array{path:string,reason:string}>
     */
    private static function storedUncovered(mixed $value): array
    {
        if (! is_array($value) || ! array_is_list($value)) {
            throw new \InvalidArgumentException('The recorded uncovered paths must be a list.');
        }

        return array_map(static function (mixed $row): array {
            $row = ValidatedData::stringMap($row);

            return ['path' => ValidatedData::string($row['path'] ?? null), 'reason' => ValidatedData::string($row['reason'] ?? null)];
        }, $value);
    }

    /** A held proof reads `waiting` until admission makes it `running`; a proof with no free CI place waits within the total admission budget.
     * @return bool whether another admission attempt was queued
     */
    private function waitForRoom(Operation $proof, string $reason, string $step): bool
    {
        if ($proof->created_at === null || $proof->created_at->lt(now()->subSeconds(self::WaitSeconds))) {
            return false;
        }
        try {
            // A proof that was cancelled while the job ran is left alone, and nothing is released or cancelled for it.
            if (! $this->whileOpen($proof->id, static fn () => null)) {
                return false;
            }
            $this->whileOpen($proof->id, fn (Operation $current) => $this->store->change($current, ['status' => OperationStatus::Waiting, 'current_step' => $step,
                'state' => [...(self::enrolled($current) ? [...self::withDeadline($current->state, self::RetrySeconds + self::PickupSeconds), ProofAdmissionJobs::IdentityKey => ProofAdmissionJobs::identity()]
                    : ($current->state ?? [])), 'capacity_wait_reason' => $reason]]));
            app(Dispatcher::class)->dispatch(new AdmitProofRun($proof->id)->delay(self::RetrySeconds));
        } catch (Throwable $exception) {
            report($exception);

            return false;
        }

        return true;
    }

    /**
     * Whether the admission of an open proof without runs missed the time by which it promised to write again. Its job may still wait
     * in the queue, so the watchdog then looks for it. A proof recorded before the deadline rule has no deadline.
     */
    public static function deadlineMissed(Operation $proof): bool
    {
        $deadline = $proof->state[self::DeadlineKey] ?? null;

        return self::enrolled($proof) && is_int($deadline) && $deadline < now()->getTimestamp();
    }

    /** Whether the proof was recorded under the deadline rule. */
    private static function enrolled(Operation $proof): bool
    {
        return ($proof->state[self::DeadlinePolicyKey] ?? null) === true;
    }

    /**
     * @param  array<string,mixed>|null  $state
     * @return array<string,mixed>
     */
    private static function withDeadline(?array $state, int $seconds): array
    {
        return [...($state ?? []), self::DeadlineKey => now()->addSeconds($seconds)->getTimestamp()];
    }

    /**
     * Ends a proof that was refused or failed at admission. A proof that already names its runs is left to its runs and the watchdog:
     * they closed the groups, and ending the proof here would leave them unsettled. The code and the message are on the Operation, as the request carried them before.
     *
     * @param  list<array{path:string,reason:string}>  $uncovered
     */
    private function fail(Operation $proof, string $code, string $message, array $uncovered): void
    {
        $this->whileOpen($proof->id, fn (Operation $current) => ValidatedData::object($current->input)['runs'] !== [] ? null : $this->store->change($current, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => $code, 'current_step' => null,
            'state' => [...($current->state ?? []), 'native_failure' => ['failed_step' => null, 'detail' => $message, 'stderr_recorded' => false]],
            'result' => ['commit' => ValidatedData::object($current->input)['commit'] ?? null, 'outcome' => 'failed', 'cases' => [],
                'selected_commands' => ValidatedData::stringList(ValidatedData::object($current->input)['selected_commands'] ?? []),
                'uncovered' => $uncovered, 'receipt_url' => null]]));
    }

    /**
     * Writes to the proof only while it is open, under its row lock, so a proof that was cancelled or ended as lost is never revived.
     *
     * @param  Closure(Operation): mixed  $write
     * @return bool whether the proof was still open
     */
    private function whileOpen(int $id, Closure $write): bool
    {
        return DB::transaction(function () use ($id, $write): bool {
            $current = Operation::query()->lockForUpdate()->find($id);
            if (! $current instanceof Operation || $current->status->terminal()) {
                return false;
            }
            $write($current);

            return true;
        });
    }

    /**
     * The title and brief of a proof run's group: a new group's, and a taken warm copy's group's from then on.
     *
     * @return array{title: string, brief: string}
     */
    private static function groupText(string $commit, string $command): array
    {
        return [
            'title' => 'Proof '.$command.' '.substr($commit, 0, 12),
            'brief' => "**Problem:**\n- Prove {$command} at commit {$commit} in an isolated proof copy.\n\n**Expected outcome:**\n- Every selected proof case for {$command} passes at commit {$commit}.\n\n**Guardrails:**\n- Run only against the trusted commit {$commit} inside its disposable proof copy.\n\n**Proof:**\n- The Swamp workflow operation-proof-run-copy executes the selected proof cases in this copy and records the verdict.",
        ];
    }

    private function group(string $commit, string $command): Task
    {
        $text = self::groupText($commit, $command);

        // A task with no subtask: its own deliverable is the proof's verdict (docs/reference/tasks.md#a-task-with-no-subtask).
        return app(CreateTaskGroupAction::class)->execute(new CreateTaskGroupData($this->settings->projectId(), $text['title'], $text['brief'], TaskGroupStatus::Todo, [],
            ProofWarmPool::Deliverables, mode: TaskMode::Manual));
    }

    private function select(string $commit, bool $all, ?string $base): ProofSelectionResult
    {
        try {
            $commits = [];
            if ($base === null) {
                $changes = $this->source->changes($commit);
            } else {
                $range = $this->source->range($base, $commit);
                $history = $range === null ? null : $this->source->history($base, $commit, $range->changes->complete ? $range->changes->paths() : []);
                if ($range === null || $history === null || ! in_array($range->status, [GitHubComparisonStatus::Ahead, GitHubComparisonStatus::Identical], true)
                    || $range->changes->mergeBase !== $base) {
                    throw new ResourceOperationException('proof.base_not_ancestor', 'The proof base must be an ancestor of the tested commit.', 409);
                }
                $changes = $range->changes;
                // Each PR commit keeps what its own rules selected for a change the head still holds. Merges, such as target syncs, add nothing.
                foreach ($history as $sha => $commitChanges) {
                    $commits[] = ['list' => $this->source->file($sha, ProofSelectionList::Path), 'paths' => $commitChanges->paths(), 'readSpec' => $this->specAt($sha)];
                }
            }
            $list = $this->source->file($commit, ProofSelectionList::Path);
            $casesFiles = ProofSelection::casesFiles($this->source->proofPaths($commit));
            $specs = [];
            $readSpec = function (string $file) use ($commit, &$specs): array {
                return $specs[$file] ??= $this->plan->definition($commit, $file);
            };
            $rules = $list === null ? null : ProofSelectionList::parse($list);
            $earlier = ProofSelection::earlier($commits, $changes->paths(), $casesFiles, $readSpec, $rules);
            $selection = ProofSelection::select($list, $changes, $all, $casesFiles, $readSpec, $earlier);
            if ($selection->cases === []) {
                return $selection;
            }
            $result = $selection->everythingBecause === null ? $this->source->caseSelection($changes->mergeBase, $commit) : null;
            $selected = [];
            foreach ($selection->cases as $candidate) {
                $codeChanged = $selection->everythingBecause !== null || array_any($changes->paths(), static function (string $path) use ($rules, $candidate): bool {
                    $rule = $rules?->match($path);

                    return $path !== $candidate['file'] && $path !== ProofSelection::BatchesFile && $rule?->kind === ProofRuleKind::Commands && in_array($candidate['command'], $rule->commands, true);
                }) || array_any($earlier['files'][$candidate['file']] ?? [],
                    static fn (string $path): bool => $path !== $candidate['file'] && $path !== ProofSelection::BatchesFile);
                // The runner also decides code changes, including explicit execution-coverage gaps.
                // Only an all-cases request or uncertain path inventory overrides its validated result.
                $ids = $selection->everythingBecause !== null ? null : ProofCaseSelection::select($result, $changes->mergeBase, $commit, $candidate);
                if ($ids === null) {
                    $selected[] = [...$candidate, 'reasons' => ['*' => $codeChanged ? 'command code changed' : 'selection uncertain']];
                } elseif ($ids !== []) {
                    $selected[] = [...$candidate, 'only' => array_keys($ids), 'reasons' => $ids];
                }
            }

            return new ProofSelectionResult($selected, $selection->uncovered, $selection->everythingBecause, $selection->mergeBase);
        } catch (GitHubApiException $exception) {
            throw ProofGitHubRefusal::from($exception, 'the cases cannot be selected');
        }
    }

    /**
     * Reads a cases file at one commit, listing the commit's cases files only when a name needs checking.
     *
     * @return callable(string):?array<string,mixed> null when the commit has no such cases file
     */
    private function specAt(string $commit): callable
    {
        $files = null;

        return function (string $file) use ($commit, &$files): ?array {
            $files ??= ProofSelection::casesFiles($this->source->proofPaths($commit));

            return in_array($file, $files, true) ? $this->plan->definition($commit, $file) : null;
        };
    }
}
