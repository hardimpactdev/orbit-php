<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\InstanceFinalize;
use App\Domain\Instances\Power\InstanceSleep;
use App\Domain\Instances\RustInstanceFinalize;
use App\Domain\Nodes\NodeSettingsProjection;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Processes\RustProcessDestroy;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Tools\AptRepositoryProjection;
use App\Domain\Tools\ReleaseToolProjection;
use App\Domain\Tools\RustAptToolSettlement;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Infrastructure\Executor\SignedExecutorJournal;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Projects the saved worker result before the durable delivery is acknowledged. */
final readonly class RustReceiptSettlement
{
    public function __construct(private DirectOperation $direct) {}

    public function observeJournal(Operation $operation): void
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $publication = $engine['receipt_publication'] ?? null;
        $deadline = $engine['deadline_ms'] ?? null;
        $now = now()->getTimestampMs();
        if (! is_array($publication) || ! is_int($expiry = $publication['expires_ms'] ?? null)
            || ! is_string($name = $publication['step'] ?? null) || ! is_int($deadline)
            || isset($engine['finished_ms']) || $now < $expiry) {
            return;
        }
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)
            ->where('name', $name)->where('status', 'sent')->first();
        if ($step === null || $step->first_order_expires_ms === null) {
            return;
        }
        $sleep = $operation->kind === InstanceSleep::Kind;
        $due = $sleep && $step->resend_at_ms !== null && $now >= $step->resend_at_ms;
        if ($now < $deadline && $operation->cancel_requested_at === null && ! $due
            && ($operation->kind !== ProofSeeds::Kind || $step->first_sent_ms === null || $now < $step->first_sent_ms + $step->budget_ms)) {
            return;
        }
        $plan = $engine['receipt_plan'] ?? null;
        $participants = is_array($plan) ? ($plan['participants'] ?? null) : null;
        if (is_array($participants) && (! in_array($step->node_id, $participants, true)
            || ($publication['node'] ?? null) !== $step->node_id || ($publication['target'] ?? null) !== $step->target)) {
            return;
        }
        try {
            $result = $sleep
                ? app(SignedExecutorJournal::class)->find($step->node_id, $operation->id.':'.$name, $step->action, $step->target,
                    $expiry - ExecutorOrderSigner::StepExpiresAfterMs, $expiry)
                : app(ExecutorJournalLookup::class)->findStep($step, $expiry);
        } catch (RuntimeException) {
            return;
        }
        if ($result === ExecutorJournalLookup::Open || $result === 'unknown') {
            return;
        }
        if ($operation->kind === RustProcessDestroy::Kind && $step->name === 'stop-unit'
            && is_array($result) && ($result['code'] ?? null) === 'unit.stop_unconfirmed') {
            $unit = data_get($plan, 'steps.stop-unit.input.unit');
            if (! is_string($unit) || ! app(RustProcessDestroy::class)->stopSettled($step->node_id, $unit)) {
                return;
            }
            // This stop's signed read shows no running service or pending systemd job. The expired or
            // cancelled Operation can release its fence, and a fresh destroy will read the live state again.
            $result = 'process_stop_settled';
        }
        DB::transaction(static function () use ($operation, $publication, $result, $sleep): void {
            if ($sleep) {
                DB::table('operations')->where('id', 0)->update(['id' => 0]);
            }
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $state = $current->state ?? [];
            $engine = ValidatedData::object($state['engine'] ?? []);
            if (($engine['receipt_publication'] ?? null) !== $publication || isset($engine['finished_ms'])) {
                return;
            }
            $state['engine'] = [...$engine, 'receipt_journal' => ['publication' => $publication, 'result' => $result]];
            $current->forceFill(['state' => $state])->save();
        });
    }

    public function apply(int $id): void
    {
        $operation = Operation::query()->findOrFail($id);
        $engine = $operation->state['engine'] ?? null;
        if ($operation->status->terminal() || ! RustReceiptPlan::owns($operation) || ! is_array($engine) || ! isset($engine['receipt_outcome'])) {
            return;
        }
        if ($operation->kind === InstanceFinalize::Kind) {
            app(RustInstanceFinalize::class)->settle($operation);

            return;
        }
        // A kind that runs only as a receipt plan has no Swamp declaration; its contribution names the projection.
        $projection = $this->direct->receiptProjection($operation) ?? $this->direct->projection($operation);
        if ($projection instanceof DirectOperationReceiptProjection) {
            $projection->applyReceipt($operation);

            return;
        }

        DB::transaction(function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal() || ! RustReceiptPlan::owns($operation)) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $outcome = $engine['receipt_outcome'] ?? null;
            if ($outcome === null) {
                return;
            }
            $outcome = ValidatedData::object($outcome);
            $status = ValidatedData::string($outcome['status']);
            $timedOut = ($outcome['timed_out'] ?? null) === true;
            $published = ($outcome['published'] ?? null) === true;
            if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('engine.receipt_outcome_invalid');
            }
            if (in_array($operation->kind, ['tool.install', 'tool.remove', 'tool.update', 'tool.converge'], true)) {
                app(RustAptToolSettlement::class)->apply($operation, [
                    ...(new EngineRun($id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                    'status' => $status,
                ], $timedOut, $published);

                return;
            }
            $projection = $this->direct->projection($operation);
            $succeeded = $status === 'succeeded';
            if ($projection instanceof NodeSettingsProjection) {
                $projection->applyReceipts($operation, [
                    ...(new EngineRun($id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                    'status' => $status,
                    'error_code' => match (true) {
                        $timedOut => 'operation.timed_out',
                        $status === 'failed' => 'node.settings_root_failed',
                        default => null,
                    },
                    ...($status === 'failed' && ! $timedOut ? ['failure' => [
                        'failed_step' => match ($outcome['failed_step']) {
                            'verify-apps-root' => 'Check owner and mode',
                            default => 'Create the apps folder',
                        },
                        'stderr_recorded' => false,
                    ]] : []),
                ]);

                return;
            }
            $step = $outcome['failed_step'];
            $code = $succeeded ? null : match ($operation->kind) {
                'tool.apt_repository_add' => $step === 'refresh-index' ? 'tool.repository_unavailable' : 'tool.repository_failed',
                'tool.apt_repository_remove' => 'tool.repository_remove_failed',
                'tool.release' => match ($step) {
                    'check-link' => 'tool.release_destination_unmanaged',
                    'check-binary' => 'tool.release_layout_mismatch',
                    'verify-link' => 'tool.release_link_failed',
                    default => 'tool.release_failed',
                },
                'fleet.peer_dns' => 'operation.native_failed',
                'cluster.router_set' => 'cluster.router_prepare_failed',
                default => throw new RuntimeException('engine.receipt_outcome_invalid'),
            };
            $data = [...(new EngineRun($id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status, 'error_code' => $code];
            if ($projection instanceof AptRepositoryProjection) {
                if ($status === 'cancelled' || $timedOut) {
                    $ended = $this->direct->project($operation, [...$data, 'error_code' => $timedOut ? 'operation.timed_out' : ($published ? $code : null)], []);
                    if (! $published) {
                        $projection->neverRan($ended);
                    } else {
                        $projection->timedOut($ended);
                    }

                    return;
                }
                $data['result'] = ['succeeded' => $succeeded, 'cleanup_complete' => true, 'repositories' => [[
                    'name' => $operation->input['name'], 'status' => $succeeded
                        ? ($operation->kind === 'tool.apt_repository_remove' ? 'removed' : 'ready') : 'failed',
                    'error_code' => $code,
                ]]];
            } elseif ($projection instanceof ReleaseToolProjection) {
                if ($timedOut) {
                    $ended = $this->direct->project($operation, [...$data, 'error_code' => 'operation.timed_out'], ['error_code' => 'operation.timed_out']);
                    $projection->refused($ended);

                    return;
                }
                $data['result'] = ['outcome' => $succeeded ? 'installed' : 'failed',
                    'installed_version' => $succeeded ? $operation->input['desired_version'] : null, 'error_code' => $code];
            } elseif ($timedOut) {
                $data['error_code'] = 'operation.timed_out';
            } elseif (! $succeeded) {
                $data['failure'] = ['failed_step' => match ($operation->kind) {
                    'fleet.peer_dns' => match ($step) {
                        'dns-hook' => 'Keep the DNS hook',
                        'dns-marker' => 'Write the DNS marker',
                        'dns-policy' => 'Set the DNS policy',
                        'private-resolution', 'public-resolution' => 'Check resolution',
                        default => null,
                    },
                    default => 'Prepare the Router',
                }, 'stderr_recorded' => false];
            }
            $projection->apply($operation, $data);
        });
    }
}
