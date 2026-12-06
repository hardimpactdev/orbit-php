<?php

declare(strict_types=1);

namespace App\Actions\Metrics;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Metrics\ExporterPackageOwnership;
use App\Domain\Metrics\ExporterPreference;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Metrics\MetricsExporterProjection;
use App\Domain\Metrics\MetricsFleetCapture;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Metrics\RustMetricsExporterAdmission;
use App\Domain\Metrics\RustMetricsExporterRemoval;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Metrics\PrometheusConfigRenderer;
use App\Infrastructure\Metrics\ServiceMetricsProjection;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use LogicException;

/** Record exporter intent and its complete public scrape configuration. */
final readonly class AdmitMetricsExporterAction
{
    public function __construct(private StartOperationAction $operations, private ExporterPreferenceRepository $preferences,
        private MetricsExporterProjection $exporters, private ServiceMetricsProjection $services,
        private PrometheusConfigRenderer $prometheus, private SwampSshExecutionInput $ssh, private ManagedNodeEligibility $eligibility) {}

    public function execute(Node $node, bool $enabled): Operation
    {
        $kind = $enabled ? 'metrics.exporter_enable' : 'metrics.exporter_disable';
        $idempotency = app(OperationIdempotency::class);
        if (($existing = $idempotency->replay($kind)) !== null) {
            return $existing;
        }
        if ($node->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException('metrics.exporter_node_inactive', 'Metrics exporters require an active Node.', 409);
        }
        if ($node->platform !== 'linux') {
            throw new ResourceOperationException('metrics.platform_unsupported', 'Metrics exporters require Linux.', 422);
        }
        $this->rejectDisableOnMetricsNode($node, $enabled);
        if (! $this->eligibility->allows($node)) {
            throw new ResourceOperationException('metrics.exporter_node_ineligible', 'Metrics exporters require managed WireGuard SSH access.', 409);
        }

        $localReady = DB::transactionLevel() === 0 && $this->qualifiesForLocalPlan($node, $kind, $enabled, $idempotency)
            && app(RustEngineWorker::class)->supportsLocalPlan(RustLocalOperation::MetricsExporter);

        return DB::transaction(function () use ($node, $enabled, $kind, $idempotency, $localReady): Operation {
            Node::query()->orderBy('id')->lockForUpdate()->firstOrFail();
            $assignments = NodeRole::query()->where('role', RoleName::Metrics)->where('status', LifecycleStatus::Active)
                ->whereHas('node', static fn ($query) => $query->where('status', LifecycleStatus::Active))->with('node')->limit(2)->get();
            if ($assignments->count() > 1) {
                throw new ResourceOperationException('metrics.assignment_drift', 'Exporter changes require one Metrics owner.', 409);
            }
            $metrics = $assignments->isEmpty() ? null : $assignments->sole()->node;
            $locked = Node::query()->whereKey($metrics instanceof Node ? $metrics->id : $node->id)->lockForUpdate()->firstOrFail();
            if (($existing = $idempotency->replay($kind)) !== null) {
                return $existing;
            }
            $this->rejectDisableOnMetricsNode($node, $enabled);
            // A disable also checks the fence on the preference-only path.
            if (! $enabled || $metrics instanceof Node) {
                MetricsMutationFence::assertAvailable();
            }
            if (! $enabled && ReconcileSwampOperations::open([$kind, 'metrics.enable', 'metrics.disable'], includeReleasedTimeouts: true)->exists()) {
                throw new ResourceOperationException('operation.target_busy', 'A Metrics change has not settled. Retry after it ends.', 409);
            }
            $preference = $enabled ? ExporterPreference::Enabled : ExporterPreference::Disabled;
            $local = $localReady && $metrics === null && $this->qualifiesForLocalPlan($locked, $kind, $enabled, $idempotency);
            if ($metrics === null && ! $local) {
                if (NodeRole::query()->where('role', RoleName::Metrics)->exists()
                    || ReconcileSwampOperations::open(['metrics.enable', 'metrics.disable'], includeReleasedTimeouts: true)->exists()) {
                    throw new ResourceOperationException('operation.target_busy', 'A Metrics role change is running; retry after it ends.', 409);
                }
                if (! $enabled) {
                    RustMetricsExporterAdmission::unavailable([$node]);
                }
                throw new ResourceOperationException('operation.kind_unavailable', 'The Gateway engine does not run exporter enable here.', 503);
            }
            $capture = app(MetricsFleetCapture::class);
            $enabledService = null;
            if (! $enabled && $metrics instanceof Node) {
                // Capture the enabled render even when a previous attempt left the preference disabled.
                $this->preferences->put($node->id, ExporterPreference::Enabled);
                $enabledService = $capture->forExporter($metrics, $node, true);
            }
            $this->preferences->put($node->id, $preference);
            $runtime = null;
            if ($metrics instanceof Node) {
                $targets = [];
                foreach ($this->exporters->for($metrics) as $item) {
                    if ($item->selection->selected) {
                        $targets[] = ['name' => $item->node->name, 'address' => (string) $item->node->wireguard_ip];
                    }
                }
                $runtime = ['assignment_id' => $assignments->sole()->id, 'ssh_execution' => $this->ssh->forNode($metrics),
                    'configuration' => $this->prometheus->render($targets, $this->services->forFleet($metrics))];
            }

            $node = $local ? $locked : $node;
            $input = ['exporter_node_id' => $node->id, 'enabled' => $enabled,
                'package_owned' => app(ExporterPackageOwnership::class)->owns($node->id),
                'ssh_execution' => $this->ssh->forNode($node), 'exporter_address' => $node->wireguard_ip, 'metrics_address' => $metrics?->wireguard_ip, 'runtime' => $runtime,
                'scrape_wait' => $this->scrapeWait((string) $node->wireguard_ip, $enabled),
                'service' => $metrics instanceof Node ? $capture->forExporter($metrics, $node, $enabled) : null];
            $requestId = request()->attributes->getString('orbit.request_id');
            if ($local) {
                $observed = $this->preferences->get($node->id);
                if ($observed !== $preference) {
                    throw new LogicException('The exporter preference readback differed from admission.');
                }

                return app(RustLocalOperation::class)->admit($kind, 'metrics', $node->id, $node->id, $input, $requestId,
                    RustLocalOperation::MetricsExporter, ['observed_preference' => $observed->value]);
            }

            $operation = $this->operations->execute($kind, 'metrics', $metrics->id, $node->id, $input, 'operator', $requestId,
                lockKey: MetricsMutationFence::LockKey, start: false);
            if ($operation->wasRecentlyCreated) {
                if ($enabled) {
                    $plan = app(RustMetricsExporterAdmission::class)->plan($node, $metrics, $operation->id, $input);
                } else {
                    $publication = data_get($input, 'service.caddy.node_id');
                    if (is_int($publication) && ! app(RoutePublicationHolds::class)->holdRun($operation, [$publication])) {
                        throw new ResourceOperationException('route.publication_held', 'A Route write holds the exporter Node. Retry when it ends.', 409);
                    }
                    $plan = app(RustMetricsExporterRemoval::class)->plan($node, $metrics, $operation->id, $input, $enabledService ?? []);
                    $operation->state = [...($operation->state ?? []), 'exporter_residue' => $plan['residue']];
                    $operation->save();
                }
                app(RustReceiptPlan::class)->bindAcrossNodes($operation, $plan['steps'], $plan['participants']);
            }

            return $operation;
        });
    }

    private function rejectDisableOnMetricsNode(Node $node, bool $enabled): void
    {
        if (! $enabled && $node->roles()->where('role', RoleName::Metrics)->exists()) {
            throw new ResourceOperationException('node.role_conflict', 'The metrics node exporter cannot be disabled.', 422);
        }
    }

    /** The root preference-only plan applies when there is no Metrics assignment or transition. */
    private function qualifiesForLocalPlan(Node $node, string $kind, bool $enabled, OperationIdempotency $idempotency): bool
    {
        return (! $enabled || request()->routeIs('metrics:exporter:enable'))
            && $idempotency->parent($kind) === null
            && OperationVersions::admit($kind) === 1
            && $this->eligibility->allows($node)
            && ! NodeRole::query()->where('role', RoleName::Metrics)->exists()
            && ! ReconcileSwampOperations::open(['metrics.enable', 'metrics.disable'], includeReleasedTimeouts: true)->exists();
    }

    /**
     * SIGHUP reloads Prometheus in the background and its target list follows a few seconds later, so the end check
     * waits up to 60 seconds for the list to show the intent, then prints it for the assert.
     *
     * @return list<string>
     */
    private function scrapeWait(string $address, bool $enabled): array
    {
        $script = $enabled
            ? 'until body=$(curl -fs "$1") && printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body"'
            : 'until body=$(curl -fs "$1") && ! printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body"';

        return ['timeout', '60', 'sh', '-c', $script, 'scrape-wait', 'http://127.0.0.1:9090/api/v1/targets?state=active', '"'.$address.':9100"'];
    }
}
