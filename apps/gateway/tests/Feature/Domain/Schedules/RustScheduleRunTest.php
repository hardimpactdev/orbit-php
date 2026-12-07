<?php

declare(strict_types=1);

use App\Data\Operations\OperationData;
use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\ScheduleRunStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('projects only the frozen invocation result after retirement', function (array $observation, string $expected, ?string $error, ?string $failedStep, ?string $detail): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-run', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $schedule = Schedule::query()->create([
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'minute',
        'calendar' => '* * * * *', 'command' => 'true', 'timeout_seconds' => 60,
        'status' => LifecycleStatus::Active, 'desired_timer_state' => 'disabled',
    ]);
    $operation = Operation::query()->create([
        'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'lock_key' => 'schedule-run:fixture', 'input' => ['id' => $schedule->id],
    ]);
    $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_plan' => ['kind' => 'schedule.run'],
        'receipt_outcome' => ['status' => 'succeeded', 'timed_out' => false, 'failed_step' => null, 'published' => true],
    ]]])->save();
    OperationEngineStep::query()->create([
        'operation_id' => $operation->id, 'name' => 'observe', 'node_id' => $node->id, 'action' => 'systemd.transient.exec.read',
        'target' => (string) $node->id, 'after' => [], 'status' => 'done', 'budget_ms' => 1000, 'resend_ms' => 1000, 'output' => json_encode($observation, JSON_THROW_ON_ERROR),
    ]);

    app(RustReceiptSettlement::class)->apply($operation->id);
    $operation->refresh();
    $data = OperationData::fromModel($operation);
    expect($operation->status->value)->toBe($expected)
        ->and($operation->error_code)->toBe($error)
        ->and($operation->failed_step)->toBe($failedStep)
        ->and($operation->result)->toBe($error === null ? ['ready' => true] : ['error_code' => $error])
        ->and($data->error)->toBe($detail === null ? null : ['code' => $error, 'detail' => $detail, 'stderr_recorded' => false])
        ->and($schedule->refresh()->last_run_status)->toBe($error === null ? ScheduleRunStatus::Success : ScheduleRunStatus::Error)
        ->and($schedule->desired_timer_state->value)->toBe('disabled');
})->with([
    'success' => [['state' => 'exited', 'exit_code' => 0], 'succeeded', null, null, null],
    'command failure' => [['state' => 'exited', 'exit_code' => 78], 'failed', 'schedule.run_failed', 'Run the command', 'The Schedule command exited with status 78.'],
    'command signalled' => [['state' => 'signalled', 'signal' => 9], 'failed', 'schedule.run_failed', 'Run the command', 'The Schedule command was terminated by signal 9.'],
    'command timed out' => [['state' => 'timed_out'], 'failed', 'schedule.run_failed', 'Run the command', 'The Schedule command exceeded its runtime limit.'],
    'boot interrupted' => [['state' => 'boot_changed'], 'interrupted', 'schedule.run_failed', 'observe', 'The Schedule run was interrupted (boot_changed).'],
]);

it('records the failed engine step and run-budget timeout diagnostics on Rust schedule.run', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-run-diag', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.3', 'public_ssh_host' => '10.44.0.3', 'user' => 'orbit',
    ]));
    $schedule = Schedule::query()->create([
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'nightly',
        'calendar' => '0 3 * * *', 'command' => 'true', 'timeout_seconds' => 7200,
        'status' => LifecycleStatus::Active, 'desired_timer_state' => 'enabled',
    ]);

    $stepFailed = Operation::query()->create([
        'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'lock_key' => 'schedule-run:step-failed', 'input' => ['id' => $schedule->id, 'run_budget_seconds' => 7320],
    ]);
    $stepFailed->forceFill(['state' => ['swamp_run_id' => 'engine-'.$stepFailed->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_plan' => ['kind' => 'schedule.run'],
        'receipt_outcome' => ['status' => 'failed', 'timed_out' => false, 'failed_step' => 'observe', 'published' => true],
    ]]])->save();
    OperationEngineStep::query()->create([
        'operation_id' => $stepFailed->id, 'name' => 'observe', 'node_id' => $node->id, 'action' => 'systemd.transient.exec.read',
        'target' => (string) $node->id, 'after' => [], 'status' => 'failed', 'error_code' => 'engine.step_budget_exceeded',
        'budget_ms' => 180_000, 'resend_ms' => 1000,
    ]);

    app(RustReceiptSettlement::class)->apply($stepFailed->id);
    $stepFailed->refresh();
    expect($stepFailed->status)->toBe(OperationStatus::Failed)
        ->and($stepFailed->error_code)->toBe('schedule.run_failed')
        ->and($stepFailed->failed_step)->toBe('observe')
        ->and(OperationData::fromModel($stepFailed)->error)->toBe([
            'code' => 'schedule.run_failed',
            'detail' => 'Engine step "observe" failed (engine.step_budget_exceeded).',
            'stderr_recorded' => false,
        ]);

    $timedOut = Operation::query()->create([
        'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'lock_key' => 'schedule-run:timed-out', 'input' => ['id' => $schedule->id, 'run_budget_seconds' => 7320],
    ]);
    $timedOut->forceFill(['state' => ['swamp_run_id' => 'engine-'.$timedOut->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 7321000, 'budget_seconds' => 7320, 'deadline_ms' => 7321000,
        'receipt_plan' => ['kind' => 'schedule.run'],
        'receipt_outcome' => ['status' => 'failed', 'timed_out' => true, 'failed_step' => null, 'published' => true],
    ]]])->save();

    app(RustReceiptSettlement::class)->apply($timedOut->id);
    $timedOut->refresh();
    expect($timedOut->status)->toBe(OperationStatus::Failed)
        ->and($timedOut->error_code)->toBe('operation.timed_out')
        ->and($timedOut->failed_step)->toBe('observe')
        ->and(OperationData::fromModel($timedOut)->error)->toBe([
            'code' => 'operation.timed_out',
            'detail' => 'The Operation exceeded its 7320-second run budget.',
        ]);
});
