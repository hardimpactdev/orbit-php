<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Infrastructure\Metrics\MetricsFootprint;
use App\Infrastructure\Metrics\PrometheusConfigRenderer;
use App\Models\Node;
use App\Support\ValidatedData;

/**
 * The receipt plan of `metrics.exporter_enable` on a fleet with a Metrics Node: the member's exporter (package, downloads,
 * files, units, PHP pools, Caddy and its firewall allows from the Metrics Node), then the Metrics Node's endpoint checks and
 * Prometheus publication. Every write is guarded by what admission read on the Node. A Node whose executor cannot run a step
 * is refused before anything is recorded; the operator converges it first, because the executor's families change only at
 * a converge.
 */
final readonly class RustMetricsExporterAdmission
{
    public const string Kind = 'metrics.exporter_enable';

    public const string PrometheusConfig = '/etc/orbit/metrics/prometheus.yml';

    public const string PrometheusContainer = 'orbit-metrics-prometheus';

    private const array MemberActions = ['apt.candidates_install', 'config.apply', 'file.delete_if_digest', 'file.download.ensure', 'file.ensure',
        'file.read', 'package.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.restart', 'ufw.ensure_rule'];

    private const array MemberFeatures = ['file.download.ensure_expected_digest', 'file.read_content', 'systemd.manager.ensure_files', 'ufw.ensure_rule_tuple'];

    /** The marker every Orbit-written exporter unit and drop-in begins with. */
    private const string ManagedMarker = '# Managed by Orbit';

    /** How much of a managed file admission reads to find the marker. */
    public const int HeadBytes = 4096;

    private const array MetricsActions = ['docker.container.signal', 'docker.promtool.validate', 'file.delete_if_digest', 'file.ensure',
        'file.overwrite_in_place', 'file.read', 'http.probe'];

    private const array MetricsFeatures = ['docker.promtool.validate_rules'];

    private const array RedirectHosts = ['release-assets.githubusercontent.com', 'objects.githubusercontent.com'];

    public function __construct(private RustReceiptPlan $worker, private MetricsFleetCapture $capture, private NodeFirewallRuleCatalog $firewall) {}

    /**
     * @param  array<string, mixed>  $input  AdmitMetricsExporterAction's intent, with `runtime` and `service`
     * @return array{steps: array<string, array<string, mixed>>, participants: list<int>}
     */
    public function plan(Node $member, Node $metrics, int $operationId, array $input): array
    {
        $stale = [];
        if (! $this->worker->available(self::Kind, $member->id, self::MemberActions, self::MemberFeatures, owned: true)) {
            $stale[] = $member;
        }
        if ($metrics->id !== $member->id
            && ! $this->worker->available(self::Kind, $metrics->id, self::MetricsActions, self::MetricsFeatures, owned: true)) {
            $stale[] = $metrics;
        } elseif ($metrics->id === $member->id
            && ! $this->worker->available(self::Kind, $member->id, [...self::MemberActions, ...self::MetricsActions], [...self::MemberFeatures, ...self::MetricsFeatures], owned: true)) {
            $stale = [$member];
        }
        if ($stale !== []) {
            self::unavailable($stale);
        }

        $service = ValidatedData::object($input['service']);
        $runtime = ValidatedData::object($input['runtime']);
        $files = RouteExecutionProof::objects($service['files']);
        $downloads = RouteExecutionProof::objects($service['downloads']);
        $pools = RouteExecutionProof::objects($service['pools']);
        $caddy = $service['caddy'] === null ? null : ValidatedData::object(ValidatedData::object($service['caddy'])['caddy']);

        $reads = ['package' => ['package.read', ['package' => MetricsFootprint::ExporterPackage]]];
        foreach ([...$files, ...$downloads] as $index => $file) {
            $reads['path-'.$index] = ['file.read', ['path' => ValidatedData::string($file['path']), 'content' => ['offset' => 0, 'length' => self::HeadBytes]]];
        }
        foreach ($pools as $index => $pool) {
            $php = ValidatedData::object($pool['php_runtime']);
            $generated = '/etc/orbit/php-fpm/'.ValidatedData::string($php['user']).'/generated';
            $reads['pool-marker-'.$index] = ['file.read', ['path' => '/etc/orbit/php-fpm/'.ValidatedData::string($php['user']).'/orbit.identity']];
            $reads['pool-main-'.$index] = ['file.read', ['path' => $generated.'/php-fpm.conf']];
            $reads['pool-current-'.$index] = ['file.read', ['path' => rtrim(ValidatedData::string($php['home']), '/').'/current']];
            $reads['pool-file-'.$index] = ['file.read', ['path' => $generated.'/pool.conf']];
        }
        if ($caddy !== null) {
            $reads['caddy'] = ['file.read', ['path' => RouteHostSteps::Caddyfile]];
        }
        $live = $this->worker->read($member->id, $reads);
        $scraper = $this->worker->read($metrics->id, ['prometheus' => ['file.read', ['path' => self::PrometheusConfig]]]);
        if ($live === null || $scraper === null) {
            self::unavailable(array_values(array_filter([$live === null ? $member : null, $scraper === null ? $metrics : null])));
        }

        $steps = [];
        if (($live['package']['present'] ?? null) !== true) {
            // Install only what is missing, at the archive's candidate; an installed exporter is kept at its version.
            $steps['install-exporter-package'] = self::step('apt.candidates_install', ['packages' => [['name' => MetricsFootprint::ExporterPackage]]]);
        }
        $steps['exporter-drop-in-directory'] = self::step('file.ensure', RouteHostSteps::directory(MetricsFootprint::ExporterDropInDirectory, 'root', 'root', '0755'));
        $steps['exporter-config-directory'] = self::step('file.ensure', RouteHostSteps::directory('/etc/orbit/service-metrics', 'root', 'root', '0755'));

        // A managed path is changed only while it is absent or Orbit's: the Orbit marker in its head, or a digest Orbit renders.
        $known = $this->capture->knownExporterDigests($metrics, $member);
        $owned = fn (string $key, string $path): ?string => self::owned($live[$key] ?? null, $path, $known[$path] ?? [], $member);
        foreach ($downloads as $index => $download) {
            $current = $owned('path-'.(count($files) + $index), ValidatedData::string($download['path']));
            if ($current === $download['checksum']) {
                continue;
            }
            $steps['exporter-download-'.$index] = [
                'action' => 'file.download.ensure', 'input' => ['path' => $download['path'], 'url' => $download['url'], 'sha256' => $download['checksum'],
                    'redirect_hosts' => self::RedirectHosts, 'max_bytes' => 64 * 1024 * 1024, 'budget_ms' => 90_000,
                    'expected' => $current === null ? 'absent' : ['sha256' => $current],
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0755']],
                'receipt_expect' => ['sha256' => $download['checksum'], 'uid' => 0, 'gid' => 0, 'mode' => 0755],
            ];
        }

        foreach ($files as $index => $file) {
            $path = ValidatedData::string($file['path']);
            $current = $owned('path-'.$index, $path);
            if ($file['ensure'] === 'absent') {
                if ($current !== null) {
                    $steps['exporter-remove-'.$index] = self::step('file.delete_if_digest', ['path' => $path, 'sha256' => $current]);
                }

                continue;
            }
            $content = ValidatedData::string($file['content']);
            $mode = ValidatedData::string($file['mode']);
            if ($current === hash('sha256', $content)) {
                continue;
            }
            // Replaced only while it still holds what admission read and found to be Orbit's.
            $steps['exporter-file-'.$index] = $current === null
                ? RustReceiptPlan::createFile($path, $content, $mode)
                : self::step('file.ensure', ['state' => 'file', 'path' => $path, 'content' => ['blob' => ['content' => $content]],
                    'from_sha256' => $current, 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => $mode]]);
        }

        $units = RouteExecutionProof::objects($service['units']);
        foreach ($units as $index => $unit) {
            if ($unit['enabled'] !== true) {
                $steps['exporter-stop-'.$index] = self::step('systemd.unit.ensure', ['unit' => $unit['service'], 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 30_000]);
            }
        }
        $running = ValidatedData::stringList(array_column(array_filter($units, static fn (array $unit): bool => $unit['enabled'] === true), 'service'));
        $steps['load-exporter-units'] = self::step('systemd.manager.ensure', ['reloaded' => true, 'budget_ms' => 30_000,
            'files' => ['nonce' => substr(hash('sha256', 'exporter-'.$operationId), 0, 32), 'marker' => '/var/lib/orbit/executor/metrics-exporter-systemd.marker', 'units' => $running]]);
        foreach ($running as $index => $unit) {
            $steps['start-exporter-'.$index] = self::step('systemd.unit.ensure', RouteHostSteps::running($unit));
            $steps['restart-exporter-'.$index] = ['action' => 'systemd.unit.restart', 'input' => ['unit' => $unit, 'budget_ms' => 30_000],
                'receipt_expect' => ['state' => 'restarted']];
        }

        foreach ($pools as $index => $pool) {
            $php = ValidatedData::object($pool['php_runtime']);
            // As php-monitor: no generated runtime yet means nothing to change; before the first release, the initial pool.
            if (($live['pool-main-'.$index]['state'] ?? null) !== 'present') {
                continue;
            }
            $user = ValidatedData::string($php['user']);
            $version = ValidatedData::string($php['version']);
            $configuration = ValidatedData::object($php['configuration']);
            $content = ValidatedData::string(($live['pool-current-'.$index]['state'] ?? null) === 'present' ? $configuration['pool'] : $configuration['initial_pool']);
            $generated = "/etc/orbit/php-fpm/{$user}/generated";
            $current = self::digest($live['pool-file-'.$index] ?? null, "{$generated}/pool.conf");
            if ($current === hash('sha256', $content)) {
                continue;
            }
            // The runtime is Orbit's when its identity marker holds this runtime's identity, whatever template rendered the pool.
            if ($current !== null && self::digest($live['pool-marker-'.$index] ?? null, "/etc/orbit/php-fpm/{$user}/orbit.identity") !== hash('sha256', ValidatedData::string($php['marker']))) {
                throw new ResourceOperationException('metrics.exporter_footprint_foreign',
                    "The PHP runtime of {$user} on {$member->name} carries no Orbit identity marker.", 409, details: ['node_id' => $member->id, 'path' => "{$generated}/pool.conf"]);
            }
            $steps['exporter-pool-'.$index] = self::step('config.apply', RouteHostSteps::apply(RouteHostSteps::CaddyLock, "metrics-pool-{$operationId}-{$index}",
                [RouteHostSteps::file("{$generated}/pool.conf", $content, $current, 'root', 'root', '0644')],
                [['kind' => 'php-fpm', 'version' => $version, 'fpm_config' => "{$generated}/php-fpm.conf", 'ini_scan_dir' => ["/etc/php/{$version}/fpm/conf.d", $generated]]],
                [['unit' => "orbit-{$user}-php{$version}-fpm.service", 'load' => 'reload']]));
        }

        if ($caddy !== null && ($caddy['unserved'] ?? false) !== true) {
            $from = self::digest($live['caddy'] ?? null, RouteHostSteps::Caddyfile);
            $content = ValidatedData::string($caddy['content']);
            if ($from !== hash('sha256', $content)) {
                $steps['exporter-caddy'] = self::step('config.apply', RouteHostSteps::caddy($content, $from));
            }
        }

        $desired = array_column(RouteExecutionProof::objects($service['rules']), 'ensure', 'port');
        foreach ($this->firewall->metricsExporterAllows($member, $metrics) as $index => $rule) {
            $steps['exporter-rule-'.$index] = self::step('ufw.ensure_rule', [
                ...$rule->executorTuple(), 'ensure' => $desired[$rule->shape->port],
            ]);
        }
        foreach (['fpm', 'caddy'] as $kind) {
            $deny = $this->firewall->metricsService($member, $metrics, $kind, false);
            if ($desired[$deny->shape->port] === 'absent') {
                $steps['exporter-deny-'.$kind] = self::step('ufw.ensure_rule', [...$deny->executorTuple(), 'ensure' => 'absent']);
            }
        }

        foreach (ValidatedData::stringList($service['checks']) as $index => $check) {
            $steps['check-endpoint-'.$index] = ['node' => $metrics->id, ...self::step('http.probe', ['url' => $check, 'budget_ms' => 30_000])];
        }

        $steps = [...$steps, ...self::prometheusSteps($metrics, $operationId, ValidatedData::string($runtime['configuration']),
            $scraper['prometheus'] ?? null)];
        $steps['scrape-target'] = ['node' => $metrics->id, ...self::step('http.probe', [
            'url' => 'http://127.0.0.1:9090/api/v1/targets?state=active', 'budget_ms' => 60_000,
            'contains' => ['"'.ValidatedData::string($input['exporter_address']).':9100"'],
        ])];

        return ['steps' => $steps, 'participants' => $metrics->id === $member->id ? [] : [$metrics->id]];
    }

    /** @return array<string,array<string,mixed>> */
    public static function prometheusSteps(Node $metrics, int $operationId, string $configuration, mixed $read): array
    {
        $steps = [];
        $published = self::digest($read, self::PrometheusConfig);
        if ($published === null) {
            self::unavailable([$metrics]);
        }
        $desired = hash('sha256', $configuration);
        if ($published !== $desired) {
            $candidate = '/etc/orbit/metrics/prometheus-candidate-exporter-'.$operationId.'.yml';
            $steps['stage-prometheus'] = ['node' => $metrics->id, ...RustReceiptPlan::createFile($candidate, $configuration)];
            $steps['validate-prometheus'] = ['node' => $metrics->id, ...self::step('docker.promtool.validate', [
                'name' => 'orbit-metrics-check-exporter-'.$operationId, 'image' => 'prom/prometheus@'.MetricsContainerPlan::PinnedImages['prom/prometheus'],
                'path' => $candidate, 'rules_path' => PrometheusConfigRenderer::HostPoolRulesPath, 'timeout_seconds' => 30,
            ])];
            // A single-file bind mount keeps its inode: the running Prometheus reads the new bytes only if they are written in place.
            $steps['publish-prometheus'] = ['node' => $metrics->id, ...self::step('file.overwrite_in_place', [
                'path' => self::PrometheusConfig, 'from_sha256' => $published, 'content' => ['blob' => ['content' => $configuration]],
            ])];
            $steps['reload-prometheus'] = self::signal($metrics);
            $steps['remove-prometheus-candidate'] = ['node' => $metrics->id,
                ...self::step('file.delete_if_digest', ['path' => $candidate, 'sha256' => $desired]), 'cleanup_after' => 'stage-prometheus'];
        }
        return $steps;
    }

    /** @return array<string,mixed> */
    public static function signal(Node $metrics): array
    {
        // The signal answers {"id", "started_at", "signal"}; check the signal sent.
        return ['node' => $metrics->id, ...self::step('docker.container.signal', [
            'name' => self::PrometheusContainer, 'signal' => 'HUP', 'timeout_seconds' => 20,
        ]), 'receipt_expect' => ['signal' => 'HUP']];
    }

    /** The digest a plain file holds, null when the path is absent; anything else at a managed path is refused. */
    public static function digest(mixed $read, string $path): ?string
    {
        $read = is_array($read) ? $read : [];
        if (($read['state'] ?? null) === 'absent') {
            return null;
        }
        if (($read['state'] ?? null) === 'present' && ($read['type'] ?? null) === 'file' && is_string($read['sha256'] ?? null)) {
            return $read['sha256'];
        }

        throw new ResourceOperationException('metrics.exporter_footprint_foreign', "{$path} is not a plain file.", 409, details: ['path' => $path]);
    }

    /**
     * The digest of a managed path that is absent (null) or Orbit's: it begins with the Orbit marker, or holds a digest Orbit
     * renders for it. Anything else is refused, so an operator's own file is never replaced or deleted.
     *
     * @param  list<string>  $known
     */
    public static function owned(mixed $read, string $path, array $known, Node $member): ?string
    {
        $digest = self::digest($read, $path);
        if ($digest === null || in_array($digest, $known, true)) {
            return $digest;
        }
        $content = is_array($read) && is_array($read['content'] ?? null) ? $read['content'] : [];
        $head = is_string($content['base64'] ?? null) ? base64_decode($content['base64'], true) : false;
        if (is_string($head) && str_starts_with($head, self::ManagedMarker)) {
            return $digest;
        }

        throw new ResourceOperationException('metrics.exporter_footprint_foreign',
            "{$path} on {$member->name} is not a file Orbit wrote.", 409, details: ['node_id' => $member->id, 'path' => $path]);
    }

    /** @param list<Node> $nodes */
    public static function unavailable(array $nodes): never
    {
        $names = array_map(static fn (Node $node): string => $node->name, $nodes);
        throw new ResourceOperationException('metrics.executor_unavailable',
            'The executor cannot run the exporter change on '.implode(', ', $names).'. Run '
            .implode(', then ', array_map(static fn (string $name): string => "node:converge {$name} --base", $names)).', then retry.',
            409, details: ['converge' => array_map(static fn (Node $node): array => ['node_id' => $node->id, 'name' => $node->name], $nodes)]);
    }

    /** @param array<string, mixed> $input
     * @return array{action: string, input: array<string, mixed>}
     */
    private static function step(string $action, array $input): array
    {
        return ['action' => $action, 'input' => $input];
    }
}
