<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationLateResult;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Proof\ProofCopyHosts;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\AptRepositoryOutcomes;
use App\Domain\Tools\ToolConvergeObservations;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Bounded results only. Converge never projects assignments or Instances. */
final readonly class NodeConvergeProjection implements DirectOperationLateResult, DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private ToolConvergeObservations $toolObservations) {}

    public function input(Operation $operation): array
    {
        $snapshot = ValidatedData::object($operation->input['_converge'] ?? []);

        return ['intent' => $snapshot['intent'] ?? [], 'execution_secrets' => $snapshot['execution_secrets'] ?? []];
    }

    /**
     * A report read after the timeout counts as on time (ToolConvergeObservations::settle); without a readable report, the run's own
     * history says whether its Tools step ran.
     */
    public function late(Operation $operation, string $status, array $result, array $run): void
    {
        $intent = ValidatedData::object(ValidatedData::object($operation->input['_converge'] ?? [])['intent'] ?? []);
        $admitted = array_column(array_map(ValidatedData::object(...), is_array($intent['tools'] ?? null) ? $intent['tools'] : []), null, 'id');
        $phase = self::phase($result, $run);
        try {
            $repositories = AptRepositoryOutcomes::validate($result['repositories'] ?? []);
        } catch (ResourceOperationException) {
            $repositories = [];
        }
        $this->toolObservations->settle($operation, $admitted, $this->toolObservations->lateObservations($result['tools'] ?? [], $admitted, $phase), $repositories);
    }

    /**
     * The Tools phase as the report shows it, or as the run's history does when there is no usable report.
     *
     * @param  array<string, mixed>  $result
     * @param  array<string, mixed>  $run
     */
    private static function phase(array $result, array $run): string
    {
        return match (data_get($result, 'phases.4.status')) {
            'succeeded' => 'completed', 'unchanged', 'skipped' => 'skipped', null => ToolConvergeObservations::phaseFromRun($run), default => 'partial',
        };
    }

    /** A convergence that never ran changed nothing. */
    public function neverRan(Operation $operation): void {}

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($locked->status->terminal() || ! RustReceiptPlan::owns($locked)) {
                return;
            }
            $engine = ValidatedData::object($locked->state['engine'] ?? null);
            $outcome = ValidatedData::object($engine['receipt_outcome']);
            $run = new EngineRun($locked->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $status = ValidatedData::string($outcome['status']);
            $cancelled = $status === 'cancelled' || ($status === 'succeeded' && $locked->cancel_requested_at !== null);
            if ($cancelled || $outcome['timed_out'] === true) {
                app(DirectOperation::class)->project($locked, [...$run->times(),
                    'status' => $cancelled ? 'cancelled' : 'failed', 'error_code' => $cancelled ? null : 'operation.timed_out'], []);

                return;
            }
            $result = self::receiptReport($locked, $outcome, $status);
            $this->apply($locked, [...$run->times(), 'status' => $status, 'result' => $result]);
        });
    }

    /** @param array<string,mixed> $outcome
     * @return array<string,mixed>
     */
    private static function receiptReport(Operation $operation, array $outcome, string $status): array
    {
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()->keyBy('name');
        $platform = $steps->get('verify-platform');
        $failed = $status === 'failed' ? ($outcome['failed_step'] === 'verify-platform' ? 'input' : 'check') : null;
        $seconds = static fn (?int $start, ?int $end): float => max(0, ($end ?? 0) - ($start ?? 0)) / 1000;
        $input = $seconds($platform?->first_sent_ms, $platform?->done_ms);
        $check = $failed === 'input' ? 0 : $seconds($steps->get('verify-agent-file')?->first_sent_ms,
            $steps->get($failed === 'check' ? ValidatedData::string($outcome['failed_step']) : 'verify-cli-file')?->done_ms);
        $row = static fn (string $name, string $status, float $elapsed = 0): array => ['name' => $name, 'status' => $status, 'changed' => 0, 'elapsed_seconds' => $elapsed];
        $digests = ValidatedData::object(data_get($operation->input, '_converge.intent.recorded_digests'));

        return [
            'outcome' => $status, 'changed' => 0, 'elapsed_seconds' => $input + $check,
            'cleanup_complete' => true, 'tools' => [], 'repositories' => [], 'browser_trust' => [], 't3_restart_deferred' => [],
            'digests' => array_intersect_key($digests, array_flip(NodeConvergeResult::Skippable)),
            'phases' => [
                $row('input', $failed === 'input' ? 'failed' : 'succeeded', $input),
                ...array_map(static fn (string $name): array => $row($name, $failed === 'input' ? 'skipped' : 'unchanged'), NodeConvergeResult::Skippable),
                $row('check', match ($failed) {
                    'input' => 'skipped',
                    'check' => 'failed',
                    default => 'succeeded',
                }, $check),
            ],
            ...($failed === null ? [] : ['failed_phase' => $failed, 'error_code' => 'operation.native_failed']),
        ];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $snapshot = ValidatedData::object($operation->input['_converge'] ?? []);
        $intent = ValidatedData::object($snapshot['intent'] ?? []);
        $admitted = array_column(array_map(ValidatedData::object(...), is_array($intent['tools'] ?? null) ? $intent['tools'] : []), null, 'id');
        try {
            $result = NodeConvergeResult::parse($data['result'] ?? null);
            $phases = array_map(ValidatedData::object(...), is_array($result['phases'] ?? null) ? $result['phases'] : []);
            $tools = $this->toolObservations->validate($result['tools'] ?? [], $admitted, $phases[4]['status'] === 'succeeded');
            $repositories = AptRepositoryOutcomes::validate($result['repositories'] ?? []);
            if (($data['status'] ?? null) !== 'succeeded' && $result['outcome'] === 'succeeded') {
                throw new ResourceOperationException('operation.result_invalid', 'An unsuccessful native run cannot report success.', 422);
            }
        } catch (ResourceOperationException $error) {
            self::recordCiRunner($operation, $intent, false);

            // Without a usable report, the run's own history says whether its Tools step ran.
            return DB::transaction(function () use ($operation, $data, $error, $admitted): Operation {
                $locked = Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail();
                if (! $locked->status->terminal()) {
                    $this->toolObservations->settle($locked, $admitted, [], []);
                }

                return app(DirectOperation::class)->project($locked, [...$data, 'status' => 'failed', 'error_code' => $error->errorCode], ['error_code' => $error->errorCode]);
            });
        }
        $data = [...$data, 'status' => $result['outcome'], 'error_code' => $result['error_code'] ?? null];

        return DB::transaction(function () use ($operation, $data, $result, $tools, $repositories, $admitted, $intent, $snapshot): Operation {
            $locked = Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail();
            if ($locked->status->terminal()) {
                return $locked;
            }
            $this->toolObservations->settle($locked, $admitted, $tools, $repositories);

            $phases = $result['phases'];
            $rolesPassed = is_array($phases) && NodeConvergeResult::passed($phases[3]);
            $result = self::recordExecutorRecipients(ValidatedData::integer($operation->node_id), $result);
            self::recordCiRunner($operation, $intent, $rolesPassed);
            if ($result['outcome'] === 'succeeded') {
                // A network intent always names the hub; the network play writes it as a host of its own.
                $digests = array_key_exists('held_digests', $snapshot)
                    ? app(NodeConvergePhaseDigest::class)->held(array_map(ValidatedData::string(...), ValidatedData::object($snapshot['held_digests'])),
                        array_map(ValidatedData::object(...), is_array($phases) ? $phases : []), ($intent['network'] ?? null) !== null)
                    : ValidatedData::object($result['digests']);
                $deferred = array_values(array_filter(is_array($result['t3_restart_deferred'] ?? null) ? $result['t3_restart_deferred'] : [], is_string(...)));
                $restartDeferred = $deferred !== [];
                if ($restartDeferred) {
                    unset($digests['roles']);
                    app(NodeConvergeDeferral::class)->remember(ValidatedData::integer($operation->node_id), $deferred);
                } else {
                    app(NodeConvergeDeferral::class)->clear(ValidatedData::integer($operation->node_id));
                }
                if (in_array('failed', array_column($tools, 'status'), true)) {
                    unset($digests['tools']);
                }
                app(NodeConvergePhaseDigest::class)->record(ValidatedData::integer($operation->node_id), $digests, full: true);
                if (! $restartDeferred && isset($snapshot['release_inputs'])) {
                    $node = Node::query()->whereKey($operation->node_id)->lockForUpdate()->firstOrFail();
                    $inputs = ValidatedData::object($snapshot['release_inputs']);
                    $recorded = $node->release_inputs ?? [];
                    $roles = array_replace((array) ($recorded['roles'] ?? []), (array) $inputs['roles']);
                    if (isset($inputs['host'])) {
                        $recorded['host'] = $inputs['host'];
                    }
                    $node->forceFill(['release_inputs' => [...$recorded, 'roles' => $roles]])->save();
                }
            }
            if ($rolesPassed) {
                foreach (is_array($intent['roles'] ?? null) ? $intent['roles'] : [] as $role) {
                    $role = ValidatedData::object($role);
                    app(GatewayPrivateDnsState::class)->record(ValidatedData::integer($operation->node_id), ValidatedData::object($role['runtime'] ?? []));
                }
            }

            return app(DirectOperation::class)->project($locked, $data, $result);
        });
    }

    /**
     * The agent phase made or read the executor's database recipient key on the Node and reported its public half: the Gateway records
     * it on the Node, where the database family reads it to seal order secrets (docs/reference/executor.md#the-database-recipient-key).
     * The Node holds the private half, so its report is the truth: a changed key replaces the record. The key stays out of the public
     * Operation result.
     *
     * @param  array<string,mixed>  $result
     * @return array<string,mixed>
     */
    private static function recordExecutorRecipients(int $nodeId, array $result): array
    {
        // The transient recipient key (docs/reference/executor.md#the-transient-recipient-key) is recorded the same way: the
        // Node's report is the truth, and the Gateway seals Schedule Run input only to the recorded key.
        foreach (['executor_database_recipient', 'executor_transient_recipient'] as $column) {
            $recipient = $result[$column] ?? null;
            unset($result[$column]);
            if (is_string($recipient)) {
                Node::query()->whereKey($nodeId)->where(static fn ($query) => $query->whereNull($column)
                    ->orWhere($column, '!=', $recipient))
                    ->update([$column => $recipient]);
            }
        }

        return $result;
    }

    /**
     * The roles phase of a converge with `ci-runner` writes or removes the seed listener's trust, writes the hold script and prepares the
     * Instance container branch, so its end records the listener by the one rule of {@see ProofSeeds::recordListener()}, and the script and
     * nested hosting by that of {@see ProofCopyHosts::recordConverge()}.
     * It never opens the listener. A CI Node that is behind the default's seed catches up after any passed converge, so a passed roles
     * phase admits a seed copy for it, as a `ci-runner` role converge does: a Node whose copy failed is not left to wait for the next
     * seed (docs/reference/development-containers.md#the-seed-on-each-ci-node). The admission takes only a Node whose record still names
     * the sender.
     *
     * @param  array<string, mixed>  $intent
     */
    private static function recordCiRunner(Operation $operation, array $intent, bool $rolesPassed): void
    {
        foreach (is_array($intent['roles'] ?? null) ? $intent['roles'] : [] as $role) {
            $role = ValidatedData::object($role);
            if (($role['role'] ?? null) === RoleName::CiRunner->value) {
                $converged = ValidatedData::integer($operation->node_id);
                ProofSeeds::recordListener($converged, ValidatedData::object($role['runtime'] ?? []), $rolesPassed, opens: false);
                ProofCopyHosts::recordConverge($converged, ValidatedData::object($role['runtime'] ?? []), $rolesPassed, sets: false);
                if ($rolesPassed) {
                    DB::afterCommit(static fn (): ?Operation => app(ProofSeeds::class)->admit('node_converge', node: $converged));
                }
            }
        }
    }
}
