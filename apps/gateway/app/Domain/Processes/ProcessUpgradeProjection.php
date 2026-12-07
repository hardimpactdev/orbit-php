<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Models\ProcessArtifact;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/**
 * The admitted upgrade input and the bounded result of `process.upgrade` (docs/reference/processes-and-schedules.md#upgrade-a-process).
 * After a pass it records the installed version; the result names before, after, outcome and the pruned versions only.
 */
final readonly class ProcessUpgradeProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string RolledBack = 'process.upgrade_rolled_back';

    public const string RollbackFailed = 'process.rollback_failed';

    /** A failure before `Switch current`, or a verified switch back: the Node runs the release it ran before. */
    private const array Untouched = ['process.artifact_layout_invalid', 'process.artifact_invalid', 'process.upgrade_failed', self::RolledBack];

    /** An end without a known result counts as untouched only when this step never ran. */
    private const string SwitchStep = 'Switch current';

    public function __construct(private DirectOperation $direct, private ProcessOperationCompletion $completion) {}

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = $engine['receipt_outcome'] ?? null;
            if ($current->status->terminal() || ! RustReceiptPlan::owns($current) || ! is_array($outcome)) {
                return;
            }
            $steps = OperationEngineStep::query()->where('operation_id', $current->id)->get()->keyBy('name');
            $verified = $steps->get('verify-stability')?->status === 'done';
            $switched = $steps->get('switch-current')?->first_order_expires_ms !== null;
            $restored = $steps->get('restore-verify-stability')?->status === 'done';
            $failed = ValidatedData::nullableString($outcome['failed_step'] ?? null);
            $before = ValidatedData::string($current->input['rust_before']);
            $status = match (true) {
                $verified => OperationStatus::Succeeded,
                $switched => OperationStatus::Failed,
                default => OperationStatus::from(ValidatedData::string($outcome['status'])),
            };
            $code = match (true) {
                $verified => null,
                $restored => self::RolledBack,
                $switched => self::RollbackFailed,
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                $status === OperationStatus::Cancelled => null,
                $failed !== null && (str_starts_with($failed, 'initial-') || in_array($failed, ['canonical-folder', 'canonical-store', 'pin-current', 'check-existing-marker'], true)) => 'process.artifact_layout_invalid',
                $failed === 'read-binary' && $steps->has('unpack-archive') => 'process.artifact_invalid',
                default => 'process.upgrade_failed',
            };
            $pruned = [];
            foreach (ValidatedData::stringList($current->input['rust_prune']) as $index => $release) {
                if ($steps->get('verify-pruned-'.$index)?->status === 'done') {
                    $pruned[] = $release;
                }
            }
            $this->apply($current, [
                ...(new EngineRun($current->id, [], ValidatedData::integer($engine['started_ms'] ?? null),
                    ValidatedData::integer($engine['finished_ms'] ?? null)))->times(),
                'status' => $status->value, 'error_code' => $code,
                'result' => ['before' => $before, 'pruned' => $pruned, ...Arr::only($outcome, ['state'])],
                ...($failed === null || $verified ? [] : ['failure' => ['failed_step' => self::failureLabel($failed), 'stderr_recorded' => false]]),
            ]);
        });
    }

    private static function failureLabel(string $step): string
    {
        return match ($step) {
            'create-stage', 'download-archive' => 'Download the release',
            'unpack-archive', 'mark-release' => 'Unpack the release',
            'read-binary', 'check-version', 'publish-release', 'verify-published', 'clean-stage' => 'Check the binary',
            'switch-current', 'read-current' => self::SwitchStep,
            'restart-unit' => 'Restart the Process',
            'read-stability', 'verify-stability' => 'Verify it runs',
            default => 'Read the installed release',
        };
    }

    public function input(Operation $operation): array
    {
        $input = $operation->input;
        if ($operation->kind !== 'process.upgrade' || $operation->target_type !== 'process' || $operation->target_id !== ($input['process_id'] ?? null)) {
            throw new ResourceOperationException('operation.execution_forbidden', 'The Process intent does not match its target.', 422);
        }
        $upgrade = Arr::only($input, ['process_id', 'name', 'folder', 'binary', 'version', 'asset', 'url', 'sha256', 'version_args']);
        if (isset($input['previous_version'])) {
            $upgrade['previous_version'] = $input['previous_version'];
        }
        $intent = ['upgrade' => $upgrade,
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail($operation->node_id))];

        return ['intent' => $intent, 'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $reported = is_array($data['result'] ?? null) ? $data['result'] : [];
        $code = ValidatedData::nullableString($data['error_code'] ?? null) ?? (is_string($reported['error_code'] ?? null) ? $reported['error_code'] : null);
        $before = self::version($reported['before'] ?? null);
        $after = ValidatedData::string($operation->input['version']);
        $result = match ($status) {
            OperationStatus::Succeeded => ['before' => $before, 'after' => $after,
                'outcome' => 'upgraded', 'pruned' => self::versions($reported['pruned'] ?? null)],
            OperationStatus::Failed, OperationStatus::Interrupted => $code === self::RolledBack
                ? ['before' => $before, 'after' => $before, 'outcome' => 'rolled_back', 'pruned' => [], 'error_code' => $code]
                : ['error_code' => $code],
            default => [],
        };
        if ($status === OperationStatus::Failed || $status === OperationStatus::Interrupted) {
            $result += Arr::only($reported, ['state']);
        }
        $untouched = in_array($code, self::Untouched, true) || ($code !== self::RollbackFailed && ! self::switched($data));

        return DB::transaction(function () use ($operation, $data, $status, $result, $untouched): Operation {
            $operation->refresh();
            $terminal = $operation->status->terminal();
            $projected = $this->direct->project($operation, $data, $result);
            if ($terminal || ! $status->terminal()) {
                return $projected;
            }
            if ($status === OperationStatus::Succeeded) {
                self::record($operation, $result);
                // A verified pass ends the failure an earlier upgrade left; other pending work, such as a runtime cleanup, stays.
                Process::query()->whereKey($operation->target_id)->whereIn('error_code', [self::RollbackFailed, self::RolledBack])
                    ->update(['status' => LifecycleStatus::Active, 'error_code' => null, 'failed_step' => null]);

                return $projected;
            }
            // A failure or cancellation before `Switch current`, or after a verified switch back, leaves the Process as it was: its
            // state, error and pending runtime cleanup stay. Any other end may have left the new release, or none, running.
            if ($untouched) {
                return $projected;
            }
            $this->completion->complete($projected, OperationOutcome::failed(self::RollbackFailed, $result));

            return $projected;
        });
    }

    /** Whether `Switch current` ran, from the native run, when the result does not say.
     * @param  array<string,mixed>  $data
     */
    private static function switched(array $data): bool
    {
        $run = is_array($data['native_run'] ?? null) ? $data['native_run'] : [];
        foreach (is_array($run['jobs'] ?? null) ? $run['jobs'] : [] as $job) {
            $steps = is_array($job) && is_array($job['steps'] ?? null) ? $job['steps'] : [];
            foreach ($steps as $step) {
                if (is_array($step) && ($step['name'] ?? null) === self::SwitchStep) {
                    // An interrupted step is recorded as `unknown`: its rename may have taken effect, so only a step that never started is untouched.
                    return ! in_array($step['status'] ?? null, ['pending', 'skipped', null], true);
                }
            }
        }

        return false;
    }

    /** Records the installed release on the artifact the upgrade was admitted for; a replaced or removed artifact keeps its own record.
     * @param  array<string,mixed>  $result
     */
    private static function record(Operation $operation, array $result): void
    {
        $input = $operation->input;
        ProcessArtifact::query()->whereKey($input['artifact_id'] ?? null)->where('process_id', $operation->target_id)
            ->where('repository', $input['repository'] ?? null)->where('asset', $input['asset_pattern'] ?? null)->where('binary', $input['binary'] ?? null)
            ->where(static fn ($query) => isset($input['recorded_version']) ? $query->where('version', $input['recorded_version']) : $query->whereNull('version'))
            ->update(['version' => $result['after'], 'sha256' => $input['sha256'],
                ...($result['before'] !== null && $result['before'] !== $result['after'] ? ['previous_version' => $result['before']] : [])]);
    }

    private static function version(mixed $version): ?string
    {
        return is_string($version) && preg_match('/\A[0-9A-Za-z][0-9A-Za-z._+-]{0,63}\z/D', $version) === 1 ? $version : null;
    }

    /** @return list<string> */
    private static function versions(mixed $versions): array
    {
        return is_array($versions) && array_is_list($versions) ? array_values(array_filter(array_map(self::version(...), $versions))) : [];
    }
}
