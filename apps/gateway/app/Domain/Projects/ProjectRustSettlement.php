<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\NativeRunTimestamp;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use LogicException;
use Throwable;

/** Persists the local plan while the caller still owns the admission or projection lock. */
final readonly class ProjectRustSettlement
{
    public const string Provider = 'project_rust_provider';

    public function __construct(private OperationStore $store, private MachineBus $bus) {}

    public static function enabled(string $kind): bool
    {
        if (! in_array('project', RustGatewayRouting::enabledFamilies(), true) || ! in_array($kind, config()->array('orbit.engine.kinds'), true)
            || OperationVersions::admit($kind) !== 1) {
            return false;
        }
        if (config()->string('orbit.rust_engine_socket') === '' || ! app(RustEngineWorker::class)->supportsLocalPlan($kind)) {
            throw new ResourceOperationException('project.gateway_unavailable', 'The Gateway could not reach the handler for this family.', 503);
        }

        return true;
    }

    public static function hasCompletedProvider(Operation $operation): bool
    {
        $engine = $operation->state['engine'] ?? null;

        return is_array($engine) && ($engine['owner'] ?? null) === 'rust' && isset($engine['provider_terminal']);
    }

    public function startProvider(Operation $operation): void
    {
        if ($operation->wasRecentlyCreated) {
            $this->store->change($operation, ['state' => [...($operation->state ?? []), self::Provider => true]]);
            app(SwampDispatch::class)->start($operation);
        }
    }

    /**
     * @param  array<string, mixed>  $data
     * @param  array<string, mixed>  $evidence
     */
    public function completed(Operation $operation, array $data, string $key, array $evidence): bool
    {
        $started = NativeRunTimestamp::parse($data['started_at'] ?? null);
        $finished = NativeRunTimestamp::parse($data['finished_at'] ?? null);
        $deadline = OperationRunBudgets::deadline($operation);
        if ($started === null || $finished === null || $finished->lessThan($started) || $deadline === null || $finished->greaterThan($deadline)) {
            return false;
        }
        $this->bind($operation, [
            $key => ['operation_id' => $operation->id, 'outcome' => $evidence],
            'provider_terminal' => [
                'started_ms' => (int) $started->getPreciseTimestamp(3),
                'finished_ms' => (int) $finished->getPreciseTimestamp(3),
            ],
        ]);

        return true;
    }

    /** @param array<string, mixed> $provider Terminal evidence from the admitted native run. */
    public function bind(Operation $operation, array $provider = []): void
    {
        $state = $operation->state ?? [];
        unset($state['swamp_start'], $state[self::Provider]);
        if ($provider !== []) {
            $state['project_native_run_id'] = $state['swamp_run_id'];
        }
        $state['swamp_run_id'] = EngineRun::runIdOf($operation->id);
        $operation->state = $state;
        $budget = $operation->kind === 'project.observe' ? 900 : OperationRunBudgets::seconds($operation);
        $started = $operation->started_at ?? $operation->created_at ?? throw new LogicException('A Project plan requires a persisted admission timestamp.');
        $deadline = (int) $started->getPreciseTimestamp(3) + $budget * 1000;
        $state['engine'] = [
            'owner' => 'rust',
            'local_plan' => $operation->kind,
            'start_pending' => true,
            'budget_seconds' => $budget,
            'deadline_ms' => $deadline,
            ...$provider,
        ];
        $this->store->change($operation, ['state' => $state]);
        DB::afterCommit(function () use ($operation, $deadline): void {
            try {
                if (in_array($operation->kind, ['project.detect', 'project.observe'], true)) {
                    $this->bus->scheduleDeadline($operation->id, substr($operation->kind, strlen('project.')), 1, $deadline + 1000);
                }
                $this->bus->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });
    }
}
