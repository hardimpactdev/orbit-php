<?php

declare(strict_types=1);

namespace App\Infrastructure\Swamp;

use App\Actions\Operations\ExpireOperationAction;
use App\Actions\Operations\FailUnreadableResultAction;
use App\Domain\InstanceMigration\InstanceMigrateProjection;
use App\Domain\Instances\Power\ExecutorFence;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationChildProjection;
use App\Domain\Operations\DirectOperationLateResult;
use App\Domain\Operations\OperationResultFields;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Schedules\ScheduleFires;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\ThreadUsage;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Jobs\Operations\FillNativeRunStepTimes;
use App\Models\Operation;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;
use Closure;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use SensitiveParameter;
use Throwable;

/** Shared command-step boundary: names into native vault env, public JSON out of stdout. */
final readonly class SwampCommandStep
{
    public function __construct(private SwampVaultExecutionCopy $copies, private WebSocketClient $socket) {}

    /** Check the identity actually published by serve before opting into an alternate workflow. */
    public function hasWorkflow(string $id, string $name): bool
    {
        try {
            $reply = $this->read('workflow.get', ['workflowIdOrName' => $id]);
        } catch (ResourceOperationException|SwampTerminalReadUnavailable) {
            return false;
        }
        $workflow = $reply['workflow'] ?? $reply['data'] ?? $reply;
        $workflow = is_array($workflow) ? ($workflow['workflow'] ?? $workflow) : [];

        return is_array($workflow) && ($workflow['id'] ?? null) === $id && ($workflow['name'] ?? null) === $name;
    }

    /** Bind this descriptor with a whole task.inputs.env vault.get expression, never run/argv.
     * @return array{vault:string,key:string}
     */
    public function executionCopy(string $vault, string $key, #[SensitiveParameter] string $value): array
    {
        return $this->copies->synchronize($vault, $key, $value);
    }

    /** @param array<string,string> $identity */
    public function findClaimedStep(string $workflow, string $key, array $identity): ?string
    {
        $reply = $this->read('workflow.run.search', ['workflow' => $workflow, 'inputs' => $identity,
            'tags' => ['orbit_start_key' => $key], 'limit' => 2]);
        $data = $reply['data'] ?? null;
        $rows = is_array($data) ? ($data['results'] ?? null) : null;
        if (($reply['total'] ?? null) === 0 && $rows === []) {
            return null;
        }
        $row = is_array($rows) ? ($rows[0] ?? null) : null;
        $tags = is_array($row) ? ($row['tags'] ?? null) : null;
        if (($reply['total'] ?? null) !== 1 || ! is_array($rows) || ! array_is_list($rows) || count($rows) !== 1
            || ! is_array($row) || ($row['workflowName'] ?? null) !== $workflow || isset($row['parentRun'])
            || ! is_array($tags) || ($tags['orbit_start_key'] ?? null) !== $key
            || ! is_string($id = $row['runId'] ?? null) || ! Str::isUuid($id)
            || ! $this->stepIdentity($row, $identity)) {
            throw $this->unavailable();
        }

        return $id;
    }

    /**
     * @param  array<string,string>  $identity
     * @return array{exit_code:int}|null
     */
    public function claimedStepExit(string $id, array $identity, string $job, string $step): ?array
    {
        $run = $this->history($id);
        if (($run['id'] ?? null) !== $id || isset($run['parentRun']) || ! $this->stepIdentity($run, $identity)) {
            throw $this->unavailable();
        }
        if (in_array($run['status'] ?? null, ['failed', 'cancelled'], true)) {
            return ['exit_code' => 125];
        }
        if (($run['status'] ?? null) !== 'succeeded') {
            return null;
        }
        $terminal = $this->terminalOutput($run, ['job' => $job, 'step' => $step], requireOutput: true);
        $exit = $terminal['exit_code'] ?? null;
        if (array_keys($terminal) !== ['exit_code'] || ! is_int($exit) || $exit < 0 || $exit > 255) {
            throw $this->unavailable();
        }

        return ['exit_code' => $exit];
    }

    /** @param array<string,mixed> $run
     * @param  array<string,string>  $identity
     */
    private function stepIdentity(array $run, array $identity): bool
    {
        $inputs = $run['inputs'] ?? null;

        return is_array($inputs) && array_all($identity, static fn (string $value, string $field): bool => ($inputs[$field] ?? null) === $value);
    }

    /** One native lookup for a lost start confirmation. Missing evidence never permits resubmission. */
    public function recoverUnbound(Operation $operation): void
    {
        $direct = app(DirectOperation::class);
        $workflow = $direct->workflowFor($operation);
        if ($workflow === null || ! $direct->usesNativeTerminal($operation)) {
            return;
        }
        $start = ['key' => $direct->startKey($operation), 'workflow' => $workflow];
        $timedOut = ExpireOperationAction::needsTerminalReceipt($operation) || InstanceMigrateProjection::unsettled($operation);
        if (! $this->canRecoverStart($operation, $start, $timedOut)) {
            return;
        }
        $reply = $this->read('workflow.run.search', [...(! $timedOut ? ['workflow' => $workflow] : []),
            'inputs' => ['operation_id' => (string) $operation->id, 'node_id' => (string) $operation->node_id, 'kind' => $operation->kind],
            'tags' => ['orbit_start_key' => $start['key']], 'limit' => 2]);
        $data = $reply['data'] ?? null;
        $rows = is_array($data) ? ($data['results'] ?? null) : null;
        if ($timedOut && ($reply['total'] ?? null) === 0 && $rows === []) {
            DB::transaction(function () use ($operation, $start): void {
                $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                if ((! ExpireOperationAction::needsTerminalReceipt($current) && ! InstanceMigrateProjection::unsettled($current))
                    || $current->kind !== $operation->kind || $current->node_id !== $operation->node_id
                    || isset($current->state['swamp_start']) !== isset($operation->state['swamp_start'])
                    || ! $this->canRecoverStart($current, $start, true)) {
                    return;
                }
                $timeout = $current->state['native_timeout'] ?? [];
                // An Operation under its signed-order fence keeps its lock until its receipt or the journal frees it.
                app(OperationStore::class)->change($current, [...(ExecutorFence::awaitsRunEnd($current) ? [] : ['lock_key' => null]),
                    'state' => [...($current->state ?? []), 'native_timeout' => [
                        ...(is_array($timeout) ? $timeout : []), 'no_run_verified_at' => now()->toISOString(),
                    ]],
                ]);
                // A verified non-start, unlike an unreadable one, proves the Operation wrote nothing.
                if (($projection = app(DirectOperation::class)->projection($current)) instanceof DirectOperationLateResult) {
                    $projection->neverRan($current);
                }
            });
            ExecutorFence::resolve($operation);

            return;
        }
        if (($reply['total'] ?? null) !== 1 || ! is_array($rows) || ! array_is_list($rows) || count($rows) !== 1 || ! is_array($rows[0])) {
            throw $this->unavailable();
        }
        $run = $rows[0];
        $runId = $run['runId'] ?? null;
        $inputs = $run['inputs'] ?? null;
        $tags = $run['tags'] ?? null;
        if (! is_string($runId) || ! Str::isUuid($runId) || isset($run['parentRun'])
            || ($run['workflowName'] ?? null) !== $workflow || ! is_array($inputs) || ! is_array($tags)
            || ($inputs['operation_id'] ?? null) !== $operation->id
            || ($inputs['node_id'] ?? null) !== $operation->node_id || ($inputs['kind'] ?? null) !== $operation->kind
            || ($tags['orbit_start_key'] ?? null) !== $start['key']) {
            throw $this->unavailable();
        }
        DB::transaction(function () use ($operation, $runId, $start): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $timedOut = ExpireOperationAction::needsTerminalReceipt($current) || InstanceMigrateProjection::unsettled($current);
            if (! $this->canRecoverStart($current, $start, $timedOut)
                || $current->node_id !== $operation->node_id || $current->kind !== $operation->kind) {
                return;
            }
            app(OperationStore::class)->change($current, ['dispatched_at' => now(), 'error_code' => $timedOut ? $current->error_code : null,
                'state' => [...($current->state ?? []), 'swamp_run_id' => $runId]]);
        });
    }

    /** @param array{key: string, workflow: string} $start */
    private function canRecoverStart(Operation $operation, array $start, bool $timedOut): bool
    {
        if (isset($operation->state['swamp_run_id']) || (! $timedOut && ($operation->status !== OperationStatus::Running || $operation->error_code !== 'swamp.start_uncertain'))) {
            return false;
        }
        $stored = $operation->state['swamp_start'] ?? null;

        return $stored === null ? $timedOut
            : is_array($stored) && ($stored['key'] ?? null) === $start['key'] && ($stored['workflow'] ?? null) === $start['workflow'];
    }

    /** Called by the shared native terminal subscriber, never by a family step.
     * @param  array<string,mixed>  $terminalRun  Native event.run, or its bound id after a late attach miss.
     * @param  array{job:string,step:string,captures?:array<string,array{job:string,step:string,field?:string,artifact?:string}>,native?:true,data?:string}  $selector  The fixed family terminal_result declaration.
     * @param  Closure(CarbonImmutable):void|null  $onTerminal  Observes the existing root read before any projection can fail.
     */
    public function projectTerminal(Operation $operation, array $terminalRun, array $selector, bool $atDeadline = false, ?Closure $onTerminal = null): Operation
    {
        $direct = app(DirectOperation::class);
        $runId = $terminalRun['id'] ?? null;
        $hasStatus = array_key_exists('status', $terminalRun);
        $terminalStatuses = ['succeeded', 'failed', 'cancelled', 'interrupted'];
        if (! is_string($runId) || ($hasStatus && ! in_array($terminalRun['status'], $terminalStatuses, true))) {
            throw $this->unavailable();
        }
        $direct->assertRun($operation, $runId);
        if (! $direct->usesNativeTerminal($operation)) {
            return $operation;
        }
        $operation->refresh();
        if ($operation->status->terminal() && ! ExpireOperationAction::needsTerminalReceipt($operation) && ! InstanceMigrateProjection::unsettled($operation)) {
            return $operation;
        }
        $run = $this->history($runId);
        $inputs = $run['inputs'] ?? null;
        $workflow = $direct->workflowFor($operation) ?? throw $this->unavailable();
        if (($run['id'] ?? null) !== $runId || ($run['workflowName'] ?? null) !== $workflow
            || ! in_array($run['status'] ?? null, [...$terminalStatuses, 'pending', 'running', 'suspended'], true)
            || ($hasStatus && $run['status'] !== $terminalRun['status']) || ! is_array($inputs)
            || ($inputs['operation_id'] ?? null) !== $operation->id || ($inputs['node_id'] ?? null) !== $operation->node_id
            || ($inputs['kind'] ?? null) !== $operation->kind) {
            throw $this->unavailable();
        }
        if ($onTerminal !== null && in_array($run['status'], $terminalStatuses, true)
            && ($completedAt = NativeRunTimestamp::parse($run['completedAt'] ?? null)) !== null) {
            $onTerminal($completedAt);
        }
        $this->projectChildren($operation, $runId, $run);
        if (! in_array($run['status'], $terminalStatuses, true)) {
            $deadline = OperationRunBudgets::deadline($operation);
            if (! $atDeadline || $deadline === null || $deadline->isFuture()) {
                // The notice that the run ended can come before serve writes its history; the job reads again.
                throw new SwampTerminalReadUnavailable;
            }

            return app(ExpireOperationAction::class)->execute($operation);
        }
        app(NativeRunProgress::class)->recordTerminalHistory($operation->id, $runId, $run);
        $operation->refresh();
        if ($operation->kind === 'instance.migrate') {
            try {
                $result = $this->terminalOutput($run, $selector, requireOutput: true);
            } catch (ResourceOperationException $exception) {
                if ($exception->errorCode !== 'swamp.terminal_result_unavailable') {
                    throw $exception;
                }
                throw new SwampTerminalOutputUnavailable($run, $exception);
            }
            $projected = $direct->projection($operation)->apply($operation, [
                'run_id' => $runId, 'status' => $run['status'], 'native_run' => $run,
                'started_at' => $run['startedAt'], 'finished_at' => $run['completedAt'],
                'result' => $result,
                'failure' => app(NativeStepFailure::class)->fromRun($run, $operation),
            ]);
            $this->fillStepTimes($projected, $runId, $run);

            return $projected;
        }
        $deadline = OperationRunBudgets::deadline($operation);
        try {
            $completedAt = is_string($run['completedAt'] ?? null) ? Carbon::parse($run['completedAt']) : null;
        } catch (Throwable) {
            throw $this->unavailable();
        }
        if ($deadline !== null && ! $deadline->isFuture() && ($completedAt === null || $completedAt->greaterThan($deadline))) {
            $operation = app(ExpireOperationAction::class)->execute($operation);
        }
        // An expiry the run beat, typically at the admission deadline before a slow start reply bound the run.
        if (ExpireOperationAction::expiredUnsettled($operation) && $completedAt !== null && $deadline !== null && $completedAt->lessThan($deadline)) {
            $operation = app(ExpireOperationAction::class)->reopen($operation, $runId);
        }
        if (ExpireOperationAction::needsTerminalReceipt($operation)) {
            return app(ExpireOperationAction::class)->settle($operation, $runId, $run['status'], $this->lateResult($operation, $run, $selector), $run);
        }
        try {
            $result = $run['status'] === 'cancelled' && $direct->projection($operation) instanceof DirectOperationChildProjection
                ? [] : $this->terminalOutput($run, $selector);
        } catch (SwampEndCheckUnmet $unmet) {
            // The run has ended, so no later read can give its result: the Operation fails now and frees its target.
            return app(FailUnreadableResultAction::class)->execute($operation, $runId, $run, $unmet->step, $unmet->stepStatus);
        }
        $status = $run['status'];
        if (in_array($status, ['failed', 'interrupted'], true) && ($result === [] || ($result['outcome'] ?? null) === 'succeeded')) {
            $result = ['error_code' => 'operation.native_failed'];
        }

        $current = DB::transaction(function () use ($direct, $operation, $runId): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $direct->assertRun($current, $runId);

            return $current;
        });
        if (ExpireOperationAction::needsTerminalReceipt($current)) {
            return app(ExpireOperationAction::class)->settle($current, $runId, $status, $this->lateResult($current, $run, $selector), $run);
        }
        if ($current->status->terminal() || isset($current->state['swamp_scheduled_result'])) {
            return $current;
        }

        // Family projections read/clean native secrets outside their own short result transaction.
        $projected = $direct->projection($current)->apply($current, [
            'run_id' => $runId, 'status' => $status, 'native_run' => $run, 'started_at' => $run['startedAt'], 'finished_at' => $run['completedAt'],
            'error_code' => in_array($status, ['failed', 'interrupted'], true) ? ($result['error_code'] ?? 'operation.native_failed') : null,
            'result' => $result, 'failure' => app(NativeStepFailure::class)->fromRun($run, $current),
        ]);
        $this->fillStepTimes($projected, $runId, $run);

        return $projected;
    }

    /**
     * The terminal result of a run that ended after the Gateway timed its Operation out, for a projection that keeps what it proved;
     * an unreadable one is empty, so it proves nothing.
     *
     * @param  array<string,mixed>  $run
     * @param  array{job:string,step:string,fallback?:string,alternatives?:list<string>,captures?:array<string,array{job:string,step:string,field?:string,artifact?:string}>,native?:true,data?:string}  $selector
     * @return array<string,mixed>
     */
    private function lateResult(Operation $operation, array $run, array $selector): array
    {
        if ($operation->error_code !== 'operation.timed_out' || ! app(DirectOperation::class)->projection($operation) instanceof DirectOperationLateResult) {
            return [];
        }
        try {
            return $this->terminalOutput($run, $selector);
        } catch (ResourceOperationException) {
            return [];
        }
    }

    /** The same declared terminal reader records completed children while their parent is open.
     * @param  array<string,mixed>  $run
     */
    private function projectChildren(Operation $operation, string $runId, array $run): void
    {
        $declarations = [];
        $direct = app(DirectOperation::class);
        foreach ($direct->pinnedChildVersions($operation) as $kind => $version) {
            $definition = $direct->definition($kind, $version);
            // A kind records its child runs through its own projection, or through the child projection it declares beside it.
            if ($definition === null) {
                continue;
            }
            $class = $definition['child_projection'] ?? $definition['projection'];
            if (! is_subclass_of($class, DirectOperationChildProjection::class)) {
                continue;
            }
            $projection = app($class);
            if ($projection instanceof DirectOperationChildProjection && $projection->acceptsParent($operation)
                && $definition['workflow'] !== ($run['workflowName'] ?? null) && isset($definition['terminal_result'])) {
                $declarations[$definition['workflow']] = [$projection, $definition['terminal_result']];
            }
        }
        if ($declarations === []) {
            return;
        }
        $children = [];
        $other = [];
        $recorded = ValidatedData::object($operation->state['native_children'] ?? []);
        foreach ($this->nestedRuns($runId, is_string($run['startedAt'] ?? null) ? $run['startedAt'] : '') as $childId) {
            if (isset($recorded[$childId])) {
                continue;
            }
            $child = $this->history($childId);
            if (($child['id'] ?? null) !== $childId || ! in_array($child['status'] ?? null, ['succeeded', 'failed', 'interrupted', 'cancelled'], true)) {
                continue;
            }
            if (is_string($child['workflowName'] ?? null) && isset($declarations[$child['workflowName']]) && $child['status'] !== 'cancelled') {
                $children[] = $child;
            } elseif (! is_string($child['workflowName'] ?? null) || ! isset($declarations[$child['workflowName']])) {
                // An ended run of a workflow no projection declares never records anything: it is not read again on the next pass.
                $other[$childId] = true;
            }
        }
        if ($other !== []) {
            DB::transaction(static function () use ($operation, $other): void {
                $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                $current->update(['state' => [...($current->state ?? []), 'native_children' => [...ValidatedData::object($current->state['native_children'] ?? []), ...$other]]]);
            });
        }
        usort($children, static fn (array $left, array $right): int => strcmp(ValidatedData::string($left['completedAt'] ?? ''), ValidatedData::string($right['completedAt'] ?? '')));
        foreach ($children as $child) {
            [$projection, $selector] = $declarations[ValidatedData::string($child['workflowName'])];
            $result = $this->terminalOutput($child, $selector);
            DB::transaction(function () use ($operation, $child, $projection, $result): void {
                $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                $recorded = ValidatedData::object($current->state['native_children'] ?? []);
                if (($current->status->terminal() && ! ExpireOperationAction::expiredUnsettled($current)) || isset($recorded[ValidatedData::string($child['id'])])) {
                    return;
                }
                $projection->applyChild($current, ValidatedData::object($child['inputs'] ?? []), $result);
                $current->update(['state' => [...($current->state ?? []), 'native_children' => [
                    ...ValidatedData::object($current->state['native_children'] ?? []), ValidatedData::string($child['id']) => true,
                ]]]);
            });
        }
        $operation->refresh();
    }

    /**
     * The step events carry no times; the terminal history has them for each step of the run and of its nested runs. Best effort:
     * a failed read leaves the times empty and never fails the projection.
     *
     * @param  array<string,mixed>  $run
     */
    private function fillStepTimes(Operation $operation, string $runId, array $run, bool $retry = true): void
    {
        $handshakes = app(SwampHandshakes::class);
        $refusals = $handshakes->refusals();
        try {
            $recorded = $this->recordedSteps($run);
            foreach ($this->nestedRuns($runId, is_string($run['startedAt'] ?? null) ? $run['startedAt'] : '') as $nested) {
                $recorded = [...$recorded, ...$this->recordedSteps($this->history($nested))];
            }
            usort($recorded, static fn (array $left, array $right): int => strcmp($left['started_at'], $right['started_at']));
            DB::transaction(function () use ($operation, $runId, $recorded): void {
                $current = Operation::query()->lockForUpdate()->find($operation->id);
                $progress = $current?->state['native_progress'] ?? null;
                if ($current === null || ! is_array($progress) || ($progress['run'] ?? null) !== $runId || ! is_array($progress['steps'] ?? null)) {
                    return;
                }
                $steps = app(NativeRunStepTimes::class)->merge($progress['steps'], $recorded);
                if ($steps === $progress['steps']) {
                    return;
                }
                $state = [...($current->state ?? []), 'native_progress' => [...$progress, 'steps' => $steps]];
                app(OperationStore::class)->change($current, ['state' => $state]);
            });
        } catch (Throwable $exception) {
            if ($retry && $handshakes->refusals() > $refusals) {
                // Serve refused a read with 429: read the times again once its window has ended.
                FillNativeRunStepTimes::dispatch($operation->id, $runId)->delay($handshakes->retryDelay());
                Log::info('The step times of a finished run are read again after the serve window.', ['operation_id' => $operation->id, 'delay_seconds' => $handshakes->retryDelay()]);

                return;
            }
            Log::warning('The step times of a finished run were not recorded.', ['operation_id' => $operation->id, 'exception_type' => $exception::class]);
        }
    }

    /** The one later read of a finished run's step times, after serve refused the first with 429. */
    public function retryStepTimes(int $operationId, string $runId): void
    {
        $operation = Operation::query()->find($operationId);
        if ($operation === null) {
            return;
        }
        try {
            $run = $this->history($runId);
        } catch (Throwable $exception) {
            Log::warning('The step times of a finished run were not recorded.', ['operation_id' => $operationId, 'exception_type' => $exception::class]);

            return;
        }
        $this->fillStepTimes($operation, $runId, $run, retry: false);
    }

    /**
     * @param  array<string,mixed>  $run
     * @return list<array{job:string,name:string,started_at:string,finished_at:string|null}>
     */
    private function recordedSteps(array $run): array
    {
        $recorded = [];
        $jobs = is_array($run['jobs'] ?? null) ? $run['jobs'] : [];
        foreach ($jobs as $job) {
            $jobName = is_array($job) ? ($job['name'] ?? null) : null;
            $steps = is_array($job) && is_array($job['steps'] ?? null) ? $job['steps'] : [];
            foreach ($steps as $step) {
                $name = is_array($step) ? ($step['name'] ?? null) : null;
                $started = is_array($step) ? ($step['startedAt'] ?? null) : null;
                $finished = is_array($step) ? ($step['completedAt'] ?? null) : null;
                if (is_string($jobName) && is_string($name) && is_string($started) && NativeRunTimestamp::parse($started) !== null) {
                    $recorded[] = ['job' => $jobName, 'name' => $name, 'started_at' => $started,
                        'finished_at' => is_string($finished) && NativeRunTimestamp::parse($finished) !== null ? $finished : null];
                }
            }
        }

        return $recorded;
    }

    /**
     * The runs a root run started, at any depth: serve lists each nested run with its parent. They started after the root did.
     *
     * @return list<string>
     */
    private function nestedRuns(string $rootId, string $since): array
    {
        $parents = [];
        for ($offset = 0; $offset < 1000; $offset += 200) {
            $reply = $this->read('workflow.run.search', ['since' => $since, 'limit' => 200, 'offset' => $offset]);
            $data = $reply['data'] ?? null;
            $page = is_array($data) && is_array($data['results'] ?? null) ? $data['results'] : [];
            foreach ($page as $row) {
                $id = is_array($row) ? ($row['runId'] ?? null) : null;
                $nested = is_array($row) && is_array($row['parentRun'] ?? null) ? $row['parentRun'] : [];
                $parent = $nested['runId'] ?? null;
                if (is_string($id) && is_string($parent)) {
                    $parents[$id] = $parent;
                }
            }
            if (count($page) < 200) {
                break;
            }
        }
        $found = [];
        $frontier = [$rootId];
        for ($depth = 0; $depth < 4 && $frontier !== []; $depth++) {
            $next = [];
            foreach ($parents as $child => $parent) {
                if (in_array($parent, $frontier, true) && ! in_array($child, $found, true)) {
                    $found[] = $child;
                    $next[] = $child;
                }
            }
            $frontier = $next;
        }

        return array_slice($found, 0, 60);
    }

    /** Records a terminal root run of one Schedule's own workflow as its fire; a running fire waits for its end. */
    public function projectScheduleFire(string $workflowId, string $runId): bool
    {
        $run = $this->history($runId);
        if (($run['id'] ?? null) !== $runId || ($run['workflowId'] ?? null) !== $workflowId || isset($run['parentRun'])
            || ! is_string($run['workflowName'] ?? null) || preg_match('/\Aschedule-([0-9a-f-]{36})\z/D', $run['workflowName'], $name) !== 1) {
            throw $this->unavailable();
        }
        $running = in_array($run['status'] ?? null, ['pending', 'running', 'suspended'], true);
        if (! is_string($run['startedAt'] ?? null) || (! $running && (! is_string($run['completedAt'] ?? null)
            || ! in_array($run['status'] ?? null, ['succeeded', 'failed', 'cancelled', 'interrupted'], true)))) {
            throw $this->unavailable();
        }
        // A fire is a task from its start; the same task gets the result when the run ends.
        app(ScheduleFires::class)->record($name[1], $run, $running ? null : $this->fireResult($run));

        return ! $running;
    }

    /** The public result of the fire's nested task-command-run, found by the fire's run id.
     * @param  array<string,mixed>  $run
     * @return array<string,mixed>
     */
    private function fireResult(array $run): array
    {
        $reply = $this->read('workflow.run.search', ['workflow' => 'task-command-run', 'inputs' => ['fire_run_id' => $run['id']], 'limit' => 1]);
        $data = $reply['data'] ?? null;
        $rows = is_array($data) && is_array($data['results'] ?? null) ? $data['results'] : [];
        $child = is_array($rows[0] ?? null) && is_string($rows[0]['runId'] ?? null) ? $this->history($rows[0]['runId']) : [];
        $result = app(NativeRunResult::class)->fromRun($child);
        if (($child['status'] ?? null) === 'succeeded' && NativeRunResult::stepStatus($result, 'Run the command') === 'succeeded') {
            return ['ready' => true];
        }
        if ($run['status'] === 'succeeded') {
            return ['ready' => true];
        }
        $tags = is_array($run['tags'] ?? null) ? $run['tags'] : [];
        $targetType = ($tags['orbit_target_type'] ?? null) === 'instance_schedules' ? 'instance' : 'node_schedules';
        $targetId = is_numeric($tags['orbit_target_id'] ?? null) ? (int) $tags['orbit_target_id'] : 0;
        $context = (new Operation)->forceFill(['target_type' => $targetType, 'target_id' => $targetId]);
        $failure = app(NativeStepFailure::class)->fromRun($child, $context)
            ?? app(NativeStepFailure::class)->fromRun($run, $context);

        return ['error_code' => 'schedule.run_failed', ...($failure === null ? [] : ['failure' => $failure])];
    }

    /** Root runs that finished since a time, oldest page first, for the once-a-minute scheduled read.
     * @return list<array<string,mixed>>
     */
    public function finishedRuns(string $since): array
    {
        $runs = [];
        for ($offset = 0; $offset < 2000; $offset += 200) {
            $reply = $this->read('workflow.run.search', ['statuses' => ['succeeded', 'failed', 'cancelled', 'interrupted'],
                'since' => $since, 'limit' => 200, 'offset' => $offset]);
            $data = $reply['data'] ?? null;
            $page = is_array($data) ? ($data['results'] ?? null) : null;
            if (! is_array($page) || ! array_is_list($page)) {
                throw $this->unavailable();
            }
            foreach ($page as $run) {
                if (is_array($run)) {
                    $runs[] = ValidatedData::object($run);
                }
            }
            $total = $data['total'] ?? $reply['total'] ?? null;
            if (count($page) < 200 || (is_int($total) && $offset + count($page) >= $total)) {
                break;
            }
        }

        return $runs;
    }

    /** A terminal scheduled root observes existing pending Operations; it never replaces their admission roots.
     * @param  array<string,mixed>  $terminalRun
     */
    public function projectScheduledTerminal(string $workflowId, array $terminalRun): bool
    {
        $direct = app(DirectOperation::class);
        $declaration = $direct->scheduledResultDefinitions()[$workflowId] ?? throw $this->unavailable();
        $runId = $terminalRun['id'] ?? null;
        if (! is_string($runId) || ! Str::isUuid($runId)
            || (isset($terminalRun['status']) && ! in_array($terminalRun['status'], ['succeeded', 'failed', 'cancelled', 'interrupted'], true))) {
            throw $this->unavailable();
        }
        $run = $this->history($runId);
        if (($run['id'] ?? null) !== $runId || ($run['workflowId'] ?? null) !== $workflowId
            || ($run['workflowName'] ?? null) !== $declaration['workflow'] || isset($run['parentRun'])) {
            throw $this->unavailable();
        }
        if (! isset($terminalRun['status']) && in_array($run['status'] ?? null, ['pending', 'running', 'suspended'], true)) {
            return false;
        }
        if (! in_array($run['status'] ?? null, ['succeeded', 'failed', 'cancelled', 'interrupted'], true)
            || (isset($terminalRun['status']) && $terminalRun['status'] !== $run['status'])
            || ! is_string($run['startedAt'] ?? null) || ! is_string($run['completedAt'] ?? null)) {
            throw $this->unavailable();
        }
        try {
            foreach ([$run['startedAt'], $run['completedAt']] as $time) {
                if (preg_match('/\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:[0-9]{2})\z/D', $time) !== 1) {
                    throw $this->unavailable();
                }
            }
            $startedAt = Carbon::parse($run['startedAt']);
            $finishedAt = Carbon::parse($run['completedAt']);
            if ($finishedAt->lessThan($startedAt)) {
                throw $this->unavailable();
            }
        } catch (Throwable) {
            throw $this->unavailable();
        }
        if (isset($declaration['projection'])) {
            // A failed run passes the result its terminal step printed, if any; an automatic-deploy fire records events before its failure assert.
            app($declaration['projection'])->applyScheduled($workflowId, $run, $this->terminalOutput($run, $declaration['terminal_result']));

            return true;
        }
        $result = $this->terminalOutput($run, $declaration['terminal_result']);
        $rows = $result[$declaration['rows'] ?? ''] ?? null;
        if (count($result) !== 1 || ! is_array($rows) || ! array_is_list($rows) || count($rows) > OperationResultFields::MaximumItems) {
            throw $this->unavailable();
        }
        $seen = [];
        foreach ($rows as $row) {
            if (! is_array($row) || count($row) !== 6 || ! is_int($row['operation_id'] ?? null) || $row['operation_id'] < 1
                || ! is_int($row['node_id'] ?? null) || $row['node_id'] < 1 || ! is_string($row['kind'] ?? null)
                || ! is_string($row['root_run_id'] ?? null) || ! Str::isUuid($row['root_run_id'])
                || ! in_array($row['status'] ?? null, ['succeeded', 'failed'], true) || ! is_array($row['result'] ?? null)
                || ($row['result'] !== [] && array_is_list($row['result'])) || isset($seen[$row['operation_id']])) {
                throw $this->unavailable();
            }
            $seen[$row['operation_id']] = true;
        }
        usort($rows, static fn (array $left, array $right): int => $left['operation_id'] <=> $right['operation_id']);
        DB::transaction(function () use ($rows, $direct, $declaration, $runId, $run, $workflowId): void {
            foreach ($rows as $row) {
                $operation = Operation::query()->lockForUpdate()->find($row['operation_id']);
                if ($operation === null || $operation->status->terminal()) {
                    continue;
                }
                if ($operation->kind !== $row['kind'] || $operation->node_id !== $row['node_id']
                    || ($direct->definition($operation)['scheduled_result'] ?? null) !== $declaration) {
                    throw $this->unavailable();
                }
                $direct->assertRun($operation, $row['root_run_id']);
                $previous = $operation->state['swamp_scheduled_result'] ?? null;
                if (is_array($previous) && (($previous['run_id'] ?? null) === $runId
                    || (is_string($previous['started_at'] ?? null) && Carbon::parse($previous['started_at'])->greaterThanOrEqualTo(Carbon::parse($run['startedAt']))))) {
                    continue;
                }
                $operation->forceFill(['state' => [...($operation->state ?? []), 'swamp_scheduled_result' => [
                    'workflow_id' => $workflowId, 'run_id' => $runId, 'native_status' => $run['status'],
                    'started_at' => $run['startedAt'], 'finished_at' => $run['completedAt'],
                ]]])->save();
                $public = $row['result'];
                if ($row['status'] === 'failed' && $public === []) {
                    $public = ['error_code' => 'operation.native_failed'];
                }
                $direct->projection($operation)->apply($operation, [
                    'run_id' => $row['root_run_id'], 'status' => $row['status'],
                    'scheduled_run_id' => $runId, 'scheduled_workflow_id' => $workflowId, 'scheduled_native_status' => $run['status'],
                    'started_at' => $operation->started_at?->toIso8601String() ?? $run['startedAt'], 'finished_at' => $run['completedAt'],
                    'error_code' => $row['status'] === 'failed' ? ($public['error_code'] ?? 'operation.native_failed') : null, 'result' => $public,
                ]);
            }
        });

        return true;
    }

    /** @param array<string,mixed> $run
     * @param  array{job:string,step:string,fallback?:string,alternatives?:list<string>,captures?:array<string,array{job:string,step:string,field?:string,artifact?:string}>,native?:true,data?:string}  $selector
     * @return array<string,mixed>
     */
    private function terminalOutput(array $run, array $selector, bool $requireOutput = false): array
    {
        $stdout = null;
        $selected = null;
        $fallback = null;
        $selectedName = $selector['step'];
        $jobs = $run['jobs'] ?? [];
        if (! is_array($jobs)) {
            throw $this->unavailable();
        }
        foreach ($jobs as $job) {
            if (! is_array($job) || ! is_array($job['steps'] ?? null)) {
                throw $this->unavailable();
            }
            if (($job['name'] ?? null) !== $selector['job']) {
                continue;
            }
            foreach ($job['steps'] as $step) {
                if (! is_array($step)) {
                    throw $this->unavailable();
                }
                if (($step['name'] ?? null) === $selector['step']) {
                    $outputs = $step['outputs'] ?? [];
                    $stdout = is_array($outputs) ? ($outputs['stdout'] ?? null) : null;
                    // Swamp inlines only a small step output in the run history; a larger one is read as its data artifact.
                    if ($stdout === null && isset($selector['data'])) {
                        $stdout = $this->artifactStdout($selector['data'], $step);
                    }
                    $selected ??= $step['status'] ?? null;
                } elseif (isset($selector['fallback']) && ($step['name'] ?? null) === $selector['fallback']) {
                    $fallback = $step;
                } elseif (in_array($step['name'] ?? null, $selector['alternatives'] ?? [], true) && ($step['status'] ?? 'skipped') !== 'skipped') {
                    // The alternative that ran is the end check.
                    $selected = $step['status'];
                    $selectedName = ValidatedData::string($step['name']);
                }
            }
        }
        // The fallback reports only when the reporting step was skipped: then its status and its stdout are the result.
        if ($fallback !== null && $selected === 'skipped' && ($fallback['status'] ?? 'skipped') !== 'skipped') {
            $outputs = $fallback['outputs'] ?? [];
            $stdout = is_array($outputs) ? ($outputs['stdout'] ?? null) : null;
            $selected = $fallback['status'];
            $selectedName = ValidatedData::string($fallback['name']);
        }
        $result = [];
        // A kind without a result-reporting step reads Swamp's own run data; its named end check must have succeeded.
        if (($selector['native'] ?? false) === true) {
            if ($run['status'] === 'succeeded' && $selected !== 'succeeded') {
                throw in_array($selected, SwampEndCheckUnmet::Final, true) ? new SwampEndCheckUnmet($selectedName, $selected) : $this->unavailable();
            }
            $result = app(NativeRunResult::class)->fromRun($run);
        } elseif (is_string($stdout) && trim($stdout) !== '') {
            try {
                if (! is_object(json_decode($stdout, flags: JSON_THROW_ON_ERROR))) {
                    throw $this->unavailable();
                }
                $result = ValidatedData::object(json_decode($stdout, true, flags: JSON_THROW_ON_ERROR));
            } catch (Throwable) {
                throw $this->unavailable();
            }
        } elseif ($run['status'] === 'succeeded') {
            // A selected step that was skipped or failed wrote no result; one that succeeded may still be read from its artifact.
            throw in_array($selected, SwampEndCheckUnmet::Final, true) ? new SwampEndCheckUnmet($selectedName, $selected) : $this->unavailable();
        } elseif ($selected === 'succeeded' && (isset($selector['data']) || $requireOutput)) {
            // A reporting step that succeeded wrote its output, also in a failed run. A read that misses it is read again.
            throw new SwampTerminalReadUnavailable;
        }

        foreach ($selector['captures'] ?? [] as $name => $capture) {
            if (array_key_exists($name, $result)) {
                continue;
            }
            foreach ($jobs as $job) {
                if (($job['name'] ?? null) !== $capture['job']) {
                    continue;
                }
                foreach ($job['steps'] as $step) {
                    if (! is_array($step) || ($step['name'] ?? null) !== $capture['step'] || ($step['status'] ?? null) !== 'succeeded') {
                        continue;
                    }
                    $outputs = is_array($step['outputs'] ?? null) ? $step['outputs'] : [];
                    if ($outputs === [] || (isset($capture['field']) && ! array_key_exists($capture['field'], $outputs))) {
                        $outputs = $this->artifactResult($step, $capture['artifact'] ?? 'result');
                    }
                    if (! isset($capture['field'])) {
                        $result[$name] = $outputs;
                    } elseif (array_key_exists($capture['field'], $outputs)) {
                        $result[$name] = $outputs[$capture['field']];
                    } else {
                        throw $this->unavailable();
                    }
                }
            }
        }

        if ($requireOutput && $selected === 'succeeded' && $result === []) {
            throw new SwampTerminalReadUnavailable;
        }

        return $result;
    }

    /** Resolve a captured result by its exact recorded identity, never the latest behavior output.
     * @param  array<string,mixed>  $step
     * @return array<string,mixed>
     */
    private function artifactResult(array $step, string $name): array
    {
        $artifacts = array_values(array_filter(is_array($step['dataArtifacts'] ?? null) ? $step['dataArtifacts'] : [],
            static fn (mixed $artifact): bool => is_array($artifact) && ($artifact['name'] ?? null) === $name));
        if (count($artifacts) !== 1) {
            throw $this->unavailable();
        }
        $artifact = $artifacts[0];
        if (! is_string($artifact['dataId'] ?? null) || ! Str::isUuid($artifact['dataId'])
            || ! is_int($artifact['version'] ?? null) || $artifact['version'] < 1) {
            throw $this->unavailable();
        }
        $reply = $this->read('data.query', [
            'predicate' => 'id == "'.$artifact['dataId'].'" && version == '.$artifact['version'],
            'limit' => 2, 'select' => '{"id": id, "name": name, "version": version, "content": content}',
        ]);
        // Native selects put their values in projected.rows and leave results empty.
        $projected = is_array($reply['data'] ?? null) ? ($reply['data']['projected'] ?? null) : null;
        $rows = is_array($projected) && ($projected['shape'] ?? null) === 'map' ? ($projected['rows'] ?? null) : null;
        $row = is_array($rows) && count($rows) === 1 ? array_first($rows) : null;
        if (! is_array($row) || ($row['id'] ?? null) !== $artifact['dataId'] || ($row['name'] ?? null) !== $name
            || ($row['version'] ?? null) !== $artifact['version']) {
            throw $this->unavailable();
        }
        $content = $row['content'] ?? null;
        // Native JSON resources are parsed by data.query; text resources still need decoding.
        if (is_string($content)) {
            $rawJson = $content;
            $content = json_decode($rawJson, true);
            if (is_array($content) && str_contains($rawJson, '"by_model"')) {
                $content = ThreadUsage::preserveByModel($content, json_decode($rawJson, false));
            }
        }
        if (! is_array($content) || array_is_list($content)) {
            throw $this->unavailable();
        }

        return ValidatedData::object($content);
    }

    /** The `stdout` of the `output` data artifact a step wrote, for a step whose output the run history did not inline.
     * @param  array<string,mixed>  $step
     */
    private function artifactStdout(string $behavior, array $step): ?string
    {
        $versions = [];
        foreach (is_array($step['dataArtifacts'] ?? null) ? $step['dataArtifacts'] : [] as $artifact) {
            if (is_array($artifact) && ($artifact['name'] ?? null) === 'output' && is_int($artifact['version'] ?? null) && $artifact['version'] > 0) {
                $versions[] = $artifact['version'];
            }
        }
        if (count($versions) !== 1) {
            return null;
        }
        $reply = $this->read('data.get', ['modelIdOrName' => $behavior, 'dataName' => 'output', 'version' => $versions[0]]);
        $content = is_array($reply['data'] ?? null) ? ($reply['data']['content'] ?? null) : null;
        $decoded = is_string($content) ? json_decode($content, true) : $content;

        return is_array($decoded) && is_string($decoded['stdout'] ?? null) ? $decoded['stdout'] : null;
    }

    /** The request-bound vault reference for one succeeded migrated Schedule journal read.
     * @return array<string,mixed>
     */
    public function scheduleInspection(string $runId, string $request): array
    {
        $run = $this->history($runId);
        $inputs = ValidatedData::object($run['inputs'] ?? []);
        $read = ValidatedData::object(ValidatedData::object($inputs['intent'] ?? [])['read'] ?? []);
        if (($run['id'] ?? null) !== $runId || ($run['workflowName'] ?? null) !== 'operation-process-container'
            || ($run['status'] ?? null) !== 'succeeded' || ($inputs['kind'] ?? null) !== 'schedule.inspect' || ($read['request'] ?? null) !== $request) {
            throw $this->unavailable();
        }

        return $this->terminalOutput($run, ['job' => 'process', 'step' => 'Read Process result', 'native' => true,
            'captures' => ['inspection' => ['job' => 'process', 'step' => 'Read Process result', 'field' => 'inspection']]]);
    }

    /** One request following a native terminal event. Receiving its response is not status polling.
     * @return array<string,mixed>
     */
    private function history(string $runId): array
    {
        $reply = $this->read('workflow.history.get', ['workflowIdOrName' => $runId]);
        $run = $reply['data'] ?? null;
        if (! is_array($run)) {
            throw $this->unavailable();
        }

        return ValidatedData::object($run);
    }

    /** @param array<string,mixed> $arguments
     * @return array<string,mixed>
     */
    private function read(string $type, array $arguments): array
    {
        $token = config('swamp.read_token');
        $address = config('swamp.address');
        $ca = config('swamp.ca_path');
        if (! is_string($token) || $token === '' || ! is_string($address) || $address === '' || ! is_string($ca) || $ca === '') {
            throw $this->unavailable();
        }
        $endpoint = new WebSocketEndpoint($address, 443, 'swamp.orbit', '/', $ca, $token);
        $connection = app(SwampConnection::class);
        // A kept connection can still have been closed by serve: SwampConnection drops it only once it is idle for longer
        // than its idle age. Then the first use fails on a dead socket, so one new connection answers the same read.
        // Every read here is idempotent. A new connection that fails is a real failure.
        $reused = $connection->holds($endpoint);
        try {
            return $this->exchange($connection, $endpoint, $type, $arguments);
        } catch (SwampTerminalReadUnavailable $exception) {
            if (! $reused) {
                throw $exception;
            }
            Log::info('The kept Swamp read connection was closed; reading on a new one.', ['request_type' => $type, 'exception_type' => ($exception->getPrevious() ?? $exception)::class]);
        }

        return $this->exchange($connection, $endpoint, $type, $arguments);
    }

    /** @param array<string,mixed> $arguments
     * @return array<string,mixed>
     */
    private function exchange(SwampConnection $connection, WebSocketEndpoint $endpoint, string $type, array $arguments): array
    {
        $id = bin2hex(random_bytes(16));
        $answered = false;
        try {
            $socket = $connection->socket($endpoint, 15, $this->socket, SwampCaller::Reconcile);
            $socket->send(['type' => $type, 'id' => $id, 'payload' => $arguments]);
            $deadline = microtime(true) + 30;
            while ($socket->isConnected() && ($remaining = $deadline - microtime(true)) > 0) {
                foreach ($socket->receive(min(1.0, $remaining)) as $message) {
                    if (($message['id'] ?? null) !== $id) {
                        continue;
                    }
                    $payload = $message['payload'] ?? null;
                    if (($message['type'] ?? null) === $type && is_array($payload)) {
                        return ValidatedData::object($payload);
                    }
                    // Serve answered with an error, such as a run whose result it no longer holds. The socket still works, so the
                    // connection stays for the next read: a burst of such reads must not make one handshake each.
                    $answered = true;
                    break 2;
                }
            }
        } catch (ResourceOperationException $exception) {
            $connection->release();
            throw $exception;
        } catch (Throwable $exception) {
            $connection->release();
            throw new SwampTerminalReadUnavailable($exception);
        }
        if ($answered) {
            throw $this->unavailable();
        }
        $connection->release();
        throw new SwampTerminalReadUnavailable;
    }

    private function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('swamp.terminal_result_unavailable', 'The native terminal result is unavailable.', 503);
    }
}
