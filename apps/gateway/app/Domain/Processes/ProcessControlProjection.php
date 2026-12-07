<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\CaddyPublicationPlan;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** Safe admitted input and bounded Process domain projection only. */
final readonly class ProcessControlProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct, private ProcessOperationCompletion $completion) {}

    public function input(Operation $operation): array
    {
        return app(ProcessLifecycleInput::class)->forOperation($operation);
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (! $current->status->terminal() && RustReceiptPlan::owns($current)
                && is_array(data_get($current->state, 'engine.receipt_outcome'))) {
                $this->apply($current, RustProcessLifecycle::outcome($current));
            }
        });
    }

    /** @param array<string,mixed> $intent
     * @return array<string,mixed>
     */
    public function inputFor(string $kind, array $intent, int $nodeId): array
    {
        $input = Arr::only($intent, ['process_id', 'agent_sha256', 'runtime', 'name', 'image', 'on_demand', 'directory', 'vite']);
        if (in_array($kind, ['process.start', 'process.restart', 'process.create', 'process.update'], true) && isset($intent['vite_plan'])) {
            $input['vite_plan'] = $intent['vite_plan'];
            $input['caddy_publication'] = CaddyPublicationPlan::forNode(Node::query()->findOrFail($nodeId));
        }

        if (in_array($kind, ['process.create', 'process.update'], true)) {
            $installation = Arr::only($intent, ['process_id', 'agent_sha256', 'runtime', 'name', 'desired', 'on_demand', 'directory', 'content_hash', 'activation_pending', 'spec', 'account_user', 'required_mount_paths', 'keyed_runtime_digest']);
            $installation['retired'] = isset($intent['retired_runtime'])
                ? ['runtime' => $intent['retired_runtime'], 'name' => $intent['retired_name']] : null;

            return ['control' => Arr::except($input, ['caddy_publication']), 'installation' => $installation, ...Arr::only($input, ['caddy_publication'])];
        }

        return $input;
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $code = ValidatedData::nullableString($data['error_code'] ?? null);
        $desired = match ($operation->kind) {
            'process.stop', 'process.destroy' => 'stopped',
            'process.start', 'process.restart' => 'running',
            'process.create', 'process.update' => ValidatedData::string($operation->input['desired']),
            default => throw new \LogicException('A Process lifecycle kind is required.'),
        };
        $state = $status === OperationStatus::Succeeded && $operation->kind !== 'process.destroy'
            ? ($operation->input['runtime'] === 'systemd'
                ? ($desired === 'running' ? 'active' : 'inactive')
                : ($desired === 'running' ? 'running' : 'exited'))
            : null;
        $result = match ($status) {
            OperationStatus::Succeeded => ['ready' => true, ...($operation->kind === 'process.destroy' ? [] : ['state' => $state])],
            OperationStatus::Failed, OperationStatus::Interrupted => [
                'error_code' => $code, ...Arr::only((array) ($data['result'] ?? []), ['state']),
            ],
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
                    default => throw new \LogicException('A terminal Process status is required.'),
                };
                $this->completion->complete($projected, $outcome);
            }

            return $projected;
        });
    }
}
