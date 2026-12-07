<?php

declare(strict_types=1);

namespace App\Infrastructure\Processes;

use App\Domain\AgentView\AgentProcessView;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessRuntimeStatusIndex;
use App\Infrastructure\Metrics\GrafanaPrometheusClient;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\Cache;
use InvalidArgumentException;
use Throwable;

/**
 * Reads every Process's live state from the Metrics role's Prometheus in one query, instead of
 * asking each Process's own Node over SSH.
 *
 * The node exporter scrapes `node_systemd_unit_state`, and cAdvisor reports every running
 * container by its `name`. A Process's unit and container names derive from its id and name, so
 * the whole fleet's runtime state is one instant query and a lookup. The answer is cached for
 * `CacheSeconds`, so every open list shares one query.
 *
 * The metric reports the same words `systemctl is-active` does, one series per state with a
 * value of 1 on the current one. A unit Prometheus has no series for is reported `inactive`:
 * systemd keeps no cgroup for a stopped unit. cAdvisor reports only running containers, so a
 * Docker Process with a series is `running` and one without is `exited`, the words
 * `docker container inspect` uses.
 *
 * The Gateway's view of the Node agents answers first, for every Process whose Node it holds fresh
 * (ADR 0148). Prometheus answers for the rest. Only when Prometheus cannot answer at all does the
 * index ask each remaining Node, which is one SSH round trip per Process and the fan-out this class
 * exists to avoid.
 */
final readonly class PrometheusProcessRuntimeStatusIndex implements ProcessRuntimeStatusIndex
{
    /** How long one fleet-wide answer serves every caller; the scrapes it reads are no fresher. */
    public const int CacheSeconds = 10;

    /**
     * How long a status observed after a start, stop, or restart outranks Prometheus: one cached
     * answer plus one scrape, with margin, after which Prometheus has a sample from after the change.
     */
    public const int ObservedSeconds = 30;

    private const string CACHE_KEY = 'processes.runtime-states';

    private const string OBSERVED_KEY = 'processes.runtime-status.';

    /** Current unit states, and every running Orbit container, in one query. */
    private const string RUNTIME_QUERY = '(node_systemd_unit_state{name=~"orbit-process-.*"} == 1)'
        .' or container_last_seen{name=~"orbit-process-.*"}';

    public function __construct(
        private GrafanaPrometheusClient $prometheus,
        private ProcessRuntimeManager $runtime,
        private SystemdProcessRenderer $systemd,
        private DockerProcessRenderer $docker,
        private AgentProcessView $agents,
    ) {}

    #[\Override]
    public function statuses(Collection $processes): array
    {
        $statuses = [];
        foreach ($this->observations($processes) as $id => $observation) {
            $statuses[$id] = $observation['runtime_status'];
        }

        return $statuses;
    }

    #[\Override]
    public function observations(Collection $processes): array
    {
        if ($processes->isEmpty()) {
            return [];
        }

        $observed = Cache::many($processes->map(static fn (Process $process): string => self::OBSERVED_KEY.$process->id)->all());
        $containers = $this->containerStatuses($processes);
        $processes = $processes->reject(static fn (Process $process): bool => array_key_exists((int) $process->id, $containers));
        if ($processes->isEmpty()) {
            return $containers;
        }
        $viewed = $this->agents->statuses($processes);
        $unanswered = $processes->contains(
            static fn (Process $process): bool => ! is_string($observed[self::OBSERVED_KEY.$process->id] ?? null)
                && ! isset($viewed[(int) $process->id]),
        );
        $states = $unanswered ? $this->runtimeStates() : [];
        $statuses = $containers;

        foreach ($processes as $process) {
            $recent = $observed[self::OBSERVED_KEY.$process->id] ?? null;
            $status = match (true) {
                is_string($recent) => $recent,
                isset($viewed[(int) $process->id]) => $viewed[(int) $process->id],
                $states === null => $this->fromNode($process),
                default => $this->fromStates($process, $states),
            };
            $statuses[(int) $process->id] = ['runtime_status' => $status, 'observed_at' => null, 'runtime_error_code' => null];
        }

        return $statuses;
    }

    /**
     * @param  Collection<int, Process>  $processes
     * @return array<int, array{runtime_status: string, observed_at: ?string, runtime_error_code: ?string}>
     */
    private function containerStatuses(Collection $processes): array
    {
        $owners = $processes->filter(static fn (Process $process): bool => Instance::isMorphType($process->owner_type))->pluck('owner_id')->unique()->all();
        $runtimes = InstanceRuntime::query()->whereIn('instance_id', $owners)->with('instance.node')->get()->keyBy('instance_id');
        $releases = Instance::query()->whereIn('id', $owners)->where(fn ($query) => $query->whereNotNull('production_release_started_at')->orWhereNotNull('production_release'))->with('node')->get()->keyBy('id');
        $pairs = [];
        foreach ($processes as $process) {
            if (Instance::isMorphType($process->owner_type) && ($instance = $releases->get($process->owner_id)) instanceof Instance) {
                $pairs[] = ['instance' => $instance, 'process' => $process];

                continue;
            }
            if (GatewayReleaseHost::hasProcess($process) && $process->owner instanceof Node && GatewayReleaseHost::target($process->owner) !== null) {
                $pairs[] = ['instance' => $process->owner, 'process' => $process];

                continue;
            }
            if (Instance::isMorphType($process->owner_type) && ($runtime = $runtimes->get($process->owner_id)) !== null) {
                $runtime->instance->setRelation('runtime', $runtime);
                $pairs[] = ['instance' => $runtime->instance, 'process' => $process];
            }
        }

        return app(ContainerProcessInspection::class)->states($pairs);
    }

    #[\Override]
    public function remember(Process $process, string $status): void
    {
        Cache::put(self::OBSERVED_KEY.$process->id, $status, self::ObservedSeconds);
    }

    #[\Override]
    public function remembered(Process $process): ?string
    {
        $status = Cache::get(self::OBSERVED_KEY.$process->id);

        return is_string($status) ? $status : null;
    }

    /**
     * Current state keyed by unit or container name, or null when Prometheus could not answer at
     * all: a fleet with no Metrics role, or one whose Grafana is unreachable, still lists its
     * Processes by asking each Node rather than reporting every one stopped. A failed read is
     * not cached.
     *
     * @return array<string, string>|null
     */
    private function runtimeStates(): ?array
    {
        $cached = Cache::get(self::CACHE_KEY);

        if (is_array($cached)) {
            $states = [];
            foreach ($cached as $name => $status) {
                if (is_string($name) && is_string($status)) {
                    $states[$name] = $status;
                }
            }

            return $states;
        }

        try {
            $response = $this->prometheus->query(self::RUNTIME_QUERY);
            $data = $response['data'] ?? null;
            $series = is_array($data) ? ($data['result'] ?? null) : null;
        } catch (Throwable) {
            return null;
        }

        if (! is_array($series)) {
            return null;
        }

        $states = [];

        foreach ($series as $entry) {
            $metric = is_array($entry) ? ($entry['metric'] ?? null) : null;
            $name = is_array($metric) ? ($metric['name'] ?? null) : null;

            if (! is_string($name)) {
                continue;
            }

            $state = $metric['state'] ?? 'running';

            if (is_string($state)) {
                $states[$name] = $state;
            }
        }

        Cache::put(self::CACHE_KEY, $states, self::CacheSeconds);

        return $states;
    }

    /** @param array<string, string> $states */
    private function fromStates(Process $process, array $states): string
    {
        try {
            return $process->runtime === ProcessRuntime::Systemd
                ? $states[$this->systemd->unitName($process)] ?? 'inactive'
                : (isset($states[$this->docker->containerName($process)]) ? 'running' : 'exited');
        } catch (InvalidArgumentException) {
            return 'unknown';
        }
    }

    private function fromNode(Process $process): string
    {
        try {
            return $this->runtime->status($process);
        } catch (Throwable) {
            return 'unknown';
        }
    }
}
