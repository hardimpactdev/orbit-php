<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Engine\EngineRun;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Deployment\ProductionContainerUnits;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\DirectOperationWorkflowChoice;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** Safe admitted input and bounded Schedule domain projection only. */
final readonly class ScheduleControlProjection implements DirectOperationProjection, DirectOperationReceiptProjection, DirectOperationWorkflowChoice
{
    public function __construct(private DirectOperation $direct, private ScheduleOperationCompletion $completion) {}

    public function workflow(Operation $operation): string
    {
        if (isset($operation->input['production_control']) && $operation->kind !== 'schedule.run') {
            return 'production-schedule-control';
        }

        return match ($operation->kind) {
            'schedule.create' => 'operation-schedule-create',
            'schedule.destroy' => 'operation-schedule-destroy',
            'schedule.run' => 'task-command-run',
            default => 'operation-schedule-control',
        };
    }

    public function input(Operation $operation): array
    {
        if (! $operation->status->terminal() && ! Schedule::query()->whereKey($operation->input['id'])->exists()) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The admitted Schedule no longer exists.', 404);
        }

        if ($operation->target_type === 'instance_schedules') {
            $instance = Instance::query()->findOrFail($operation->target_id);
            $target = ProductionContainerRelease::target($instance);
            if (($operation->input['production_control'] ?? null) != $target) {
                throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule target changed after admission.', 409);
            }
            if ($target !== null && $operation->kind !== 'schedule.run') {
                $id = ValidatedData::string($operation->input['id']);
                $schedule = Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)
                    ->whereKey($id)->firstOrFail();
                $action = substr($operation->kind, strlen('schedule.'));
                $units = $action === 'create' ? array_values(array_filter(app(ProductionContainerUnits::class)->forInstance($instance, routed: false)['units'],
                    fn (array $u): bool => in_array($u['name'], ['orbit-schedule-'.$id.'.service', 'orbit-schedule-'.$id.'.timer'], true))) : [];
                $plan = ['instance_id' => $instance->id, 'release' => $target['release'], 'id' => $schedule->id, 'action' => $action, 'units' => $units];

                return ['intent' => ['target' => $target, 'id' => $id, 'action' => $action, 'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)],
                    'execution_secrets' => ['control' => app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'schedule-control-operation-'.$operation->id, json_encode($plan, JSON_THROW_ON_ERROR))]];
            }
        }

        if ($operation->kind === 'schedule.enable') {
            return ['intent' => ['schedule' => ['id' => $operation->input['id']],
                'ssh_execution' => app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail($operation->node_id))],
                'execution_secrets' => []];
        }

        if (in_array($operation->kind, ['schedule.create', 'schedule.destroy'], true)) {
            return ['intent' => ['schedule' => Arr::only($operation->input, ['id', 'command_hash', 'user', 'group', 'home', 'working_directory', 'shell', 'login_shell', 'calendar', 'timeout_seconds', 'desired']),
                'cascade' => $operation->input['cascade'] ?? false,
                'ssh_execution' => app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail($operation->node_id))],
                'execution_secrets' => []];
        }

        if ($operation->kind === 'schedule.run') {
            $source = app(ScheduleOperationSecrets::class);
            $owner = $source->ownerId($operation);
            if ($owner === null) {
                throw new ResourceOperationException('operation.execution_forbidden', 'The Schedule command does not belong to this target.', 422);
            }
            $ssh = app(SwampSshExecutionInput::class)->forNode(Node::query()->findOrFail($operation->node_id));
            $command = $source->resolve($operation, $owner, 'command', 'command');

            return ['intent' => ['schedule' => [...Arr::only($operation->input, ['id', 'command_hash', 'user', 'login_shell', 'timeout_seconds']),
                'working_directory' => $operation->input['working_directory'] ?? '', 'shell' => $operation->input['shell'] ?? ''],
                'ssh_execution' => $ssh, ...Arr::only($operation->input, ['container', 'production_control'])],
                'execution_secrets' => ['command' => app(SwampCommandStep::class)->executionCopy(
                    'orbit-control-inputs', 'schedule-run-operation-'.$operation->id, ValidatedData::string($command->value),
                )]];
        }

        return Arr::only($operation->input, ['id', 'command_hash', 'user', 'group', 'home', 'working_directory', 'shell', 'login_shell', 'calendar', 'timeout_seconds', 'desired', 'cascade']);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $code = ValidatedData::nullableString($data['error_code'] ?? null);
        if ($operation->kind === 'schedule.run' && $code === 'operation.native_failed') {
            $code = 'schedule.run_failed';
            $data['error_code'] = $code;
        }
        $result = match ($status) {
            OperationStatus::Succeeded => ['ready' => true],
            OperationStatus::Failed, OperationStatus::Interrupted => ['error_code' => $code],
            default => [],
        };

        return DB::transaction(function () use ($operation, $data, $status, $code, $result): Operation {
            $operation->refresh();
            $terminal = $operation->status->terminal();
            $projected = $this->direct->project($operation, $data, $result);
            if (! $terminal && $status->terminal()) {
                $outcome = match ($status) {
                    OperationStatus::Succeeded => OperationOutcome::succeeded($result),
                    OperationStatus::Failed => OperationOutcome::failed(ValidatedData::string($code), $result),
                    OperationStatus::Cancelled => OperationOutcome::cancelled(),
                    OperationStatus::Interrupted => OperationOutcome::interrupted($code, $result),
                    default => throw new \LogicException('A terminal Schedule status is required.'),
                };
                $this->completion->complete($projected, $outcome);
            }

            return $projected;
        });
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $container = ($operation->input['container_schedule'] ?? false) === true;
            if ((! $container && $operation->kind !== RustScheduleRun::Kind) || $operation->status->terminal() || ! RustReceiptPlan::owns($operation)) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::string($outcome['status']);
            if ($container) {
                $error = match (true) {
                    ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                    $status !== 'failed' => null,
                    ($outcome['failed_step'] ?? null) === 'check-container' => 'schedule.target_inactive',
                    $operation->kind === 'schedule.create' => 'schedule.install_failed',
                    $operation->kind === 'schedule.destroy' => 'schedule.remove_failed',
                    $operation->kind === 'schedule.run' => 'schedule.run_failed',
                    default => 'schedule.activation_failed',
                };
                $run = new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
                $this->apply($operation, [...$run->times(), 'status' => $error === null ? $status : 'failed', 'error_code' => $error]);

                return;
            }
            $observed = OperationEngineStep::query()->where('operation_id', $operation->id)
                ->where('name', 'observe')->where('status', 'done')->first()?->output;
            $value = $observed === null ? [] : ValidatedData::object(json_decode($observed, true, flags: JSON_THROW_ON_ERROR));
            $error = null;
            $failure = null;
            if (($outcome['timed_out'] ?? false) === true) {
                $status = 'failed';
                $error = 'operation.timed_out';
                $budget = OperationRunBudgets::seconds($operation);
                $step = is_string($outcome['failed_step'] ?? null) ? $outcome['failed_step'] : 'observe';
                $failure = ['failed_step' => $step, 'detail' => "The Operation exceeded its {$budget}-second run budget.", 'stderr_recorded' => false];
            } elseif ($status === 'failed') {
                $error = 'schedule.run_failed';
                $stepName = is_string($outcome['failed_step'] ?? null) ? $outcome['failed_step'] : null;
                $stepError = $stepName === null ? null : OperationEngineStep::query()
                    ->where('operation_id', $operation->id)->where('name', $stepName)->value('error_code');
                $detail = is_string($stepName) && is_string($stepError)
                    ? "Engine step \"{$stepName}\" failed ({$stepError})."
                    : 'The Schedule execution step failed.';
                $failure = ['failed_step' => $stepName ?? 'observe', 'detail' => $detail, 'stderr_recorded' => false];
            } elseif ($status === 'succeeded' && in_array($value['state'] ?? null, ['boot_changed', 'absent', 'quiescent'], true)) {
                $status = 'interrupted';
                $error = 'schedule.run_failed';
                $failure = ['failed_step' => 'observe', 'detail' => 'The Schedule run was interrupted ('.ValidatedData::string($value['state']).').', 'stderr_recorded' => false];
            } elseif ($status === 'succeeded' && (($value['state'] ?? null) !== 'exited' || ($value['exit_code'] ?? null) !== 0)) {
                $status = 'failed';
                $error = 'schedule.run_failed';
                $detail = match ($value['state'] ?? null) {
                    'exited' => 'The Schedule command exited with status '.(is_int($value['exit_code'] ?? null) ? (string) $value['exit_code'] : 'unknown').'.',
                    'signalled' => 'The Schedule command was terminated by signal '.(is_int($value['signal'] ?? null) ? (string) $value['signal'] : 'unknown').'.',
                    'timed_out' => 'The Schedule command exceeded its runtime limit.',
                    default => 'The Schedule command did not exit cleanly.',
                };
                $failure = ['failed_step' => 'Run the command', 'detail' => $detail, 'stderr_recorded' => false];
            }
            $run = new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $this->apply($operation, [...$run->times(), 'status' => $status, 'error_code' => $error, ...($failure === null ? [] : ['failure' => $failure])]);
        });
    }
}
