<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Routes\CaddyfileContentRead;
use App\Domain\Routes\CaddyfileGroups;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\NodeFirewallRuleCatalog;
use App\Infrastructure\Metrics\MetricsFootprint;
use App\Models\Node;
use App\Support\ValidatedData;

final readonly class RustMetricsExporterRemoval
{
    private const string Kind = 'metrics.exporter_disable';

    private const string Targets = 'http://127.0.0.1:9090/api/v1/targets?state=active';

    // The same stock Incus service defaults checked by the attached Node service runner.
    private const string IncusDropIn = '/run/systemd/system/service.d/zzz-lxc-service.conf';

    private const string IncusDropInDigest = '384d7ac5a5316a90e8991bdae8ad54142aa0417ca45695dbae6b635f9d515677';

    private const array MemberActions = ['file.read', 'file.delete_if_digest', 'package.read', 'package.ensure', 'systemd.unit.read',
        'systemd.unit.ensure', 'systemd.manager.ensure', 'ufw.rule.list', 'ufw.ensure_rule'];

    private const array MemberFeatures = ['file.read_content', 'systemd.unit.read_effective',
        'systemd.unit.ensure_expected_identity', 'systemd.unit.ensure_reset_failed', 'systemd.manager.ensure_force',
        'ufw.rule.list_untagged', 'ufw.ensure_rule_tuple'];

    private const array ScraperActions = ['file.read', 'file.ensure', 'file.overwrite_in_place', 'file.delete_if_digest',
        'docker.promtool.validate', 'docker.container.signal', 'http.probe'];

    public function __construct(private RustReceiptPlan $worker, private MetricsFleetCapture $capture, private NodeFirewallRuleCatalog $firewall) {}

    /**
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>  $enabledService
     * @return array{steps:array<string,array<string,mixed>>, participants:list<int>, residue:list<array<string,mixed>>}
     */
    public function plan(Node $member, Node $metrics, int $operationId, array $input, array $enabledService): array
    {
        $service = ValidatedData::object($input['service']);
        $pools = RouteExecutionProof::objects($service['pools']);
        $caddy = data_get($service, 'caddy.caddy');
        $publication = $pools !== [] || (is_array($caddy) && ($caddy['unserved'] ?? false) !== true);
        $stale = [];
        if (! $this->worker->available(self::Kind, $member->id, [...self::MemberActions, ...($publication ? ['config.apply'] : [])], self::MemberFeatures, owned: true)) {
            $stale[] = $member;
        }
        if (! $this->worker->available(self::Kind, $metrics->id, self::ScraperActions, ['docker.promtool.validate_rules', 'http.probe.body'], owned: true)) {
            $stale[] = $metrics;
        }
        if ($stale !== []) {
            RustMetricsExporterAdmission::unavailable($stale);
        }

        $paths = array_values(array_unique(array_map(
            static fn (array $file): string => ValidatedData::string($file['path']),
            RouteExecutionProof::objects($service['files']),
        )));
        $units = MetricsFootprint::ExporterUnits;
        $reads = [
            'package' => ['package.read', ['package' => MetricsFootprint::ExporterPackage]],
            'firewall' => ['ufw.rule.list', ['comment_prefix' => 'orbit:metrics-']],
            'legacy-firewall' => ['ufw.rule.list', ['comment_prefix' => '']],
            'incus-drop-in' => self::file(self::IncusDropIn),
        ];
        foreach ($paths as $index => $path) {
            $reads['path-'.$index] = self::file($path);
        }
        foreach ($units as $index => $unit) {
            $reads['unit-'.$index] = ['systemd.unit.read', self::effective($unit)];
        }
        foreach ($pools as $index => $pool) {
            $php = ValidatedData::object($pool['php_runtime']);
            $root = '/etc/orbit/php-fpm/'.ValidatedData::string($php['user']);
            $reads['pool-marker-'.$index] = self::file($root.'/orbit.identity');
            $reads['pool-main-'.$index] = self::file($root.'/generated/php-fpm.conf');
            $reads['pool-file-'.$index] = self::file($root.'/generated/pool.conf');
            $reads['pool-current-'.$index] = self::file(rtrim(ValidatedData::string($php['home']), '/').'/current');
        }
        if (is_array($caddy) && ($caddy['unserved'] ?? false) !== true) {
            $reads['caddy'] = self::file(RouteHostSteps::Caddyfile);
        }

        $live = $this->worker->read($member->id, $reads);
        $scraper = $this->worker->read($metrics->id, ['prometheus' => self::file(RustMetricsExporterAdmission::PrometheusConfig)]);
        if ($live === null || $scraper === null) {
            RustMetricsExporterAdmission::unavailable(array_values(array_filter([$live === null ? $member : null, $scraper === null ? $metrics : null])));
        }
        $steps = $this->withdrawScrapes($metrics, $operationId, $input, $scraper['prometheus']);
        $known = $this->capture->knownExporterDigests($metrics, $member, $enabledService);
        $heads = [];
        foreach ($paths as $index => $path) {
            $observed = $live['path-'.$index];
            if (($observed['type'] ?? null) === 'file' && $path !== MetricsFootprint::ZfsSamples
                && ! in_array($observed['sha256'] ?? null, $known[$path] ?? [], true)) {
                $heads['path-'.$index] = self::file($path, RustMetricsExporterAdmission::HeadBytes);
            }
        }
        $markers = $heads === [] ? [] : $this->worker->read($member->id, $heads);
        if ($markers === null) {
            RustMetricsExporterAdmission::unavailable([$member]);
        }
        $residue = [];
        $owned = [];
        foreach ($paths as $index => $path) {
            $observed = $live['path-'.$index];
            if ($path === MetricsFootprint::ZfsSamples && ($observed['type'] ?? null) === 'file') {
                // Older collectors emitted changing pool samples with no ownership marker.
                $residue[] = ['path' => $path, 'reason' => 'unmarked_sample'];
                continue;
            }
            $digest = RustMetricsExporterAdmission::owned($markers['path-'.$index] ?? $observed, $path, $known[$path] ?? [], $member);
            if ($digest !== null) {
                $owned[$path] = $digest;
            }
        }

        $packageService = MetricsFootprint::ExporterService.'.service';
        $packaged = $live['unit-0'];
        $packagePresent = ($live['package']['present'] ?? null) === true;
        $packageOwned = ($input['package_owned'] ?? false) === true;
        $incusFile = ['type' => 'file', 'uid' => 0, 'sha256' => self::IncusDropInDigest];
        $stockIncus = array_all($incusFile, static fn (mixed $value, string $key): bool => ($live['incus-drop-in'][$key] ?? null) === $value);
        $verifyIncus = self::step('file.read', ['path' => self::IncusDropIn], $incusFile);
        $packageOverrides = self::serviceOverrides($packaged, $stockIncus);
        $stockService = self::stockPackageUnit($packageService, $packaged, $packageOverrides);
        $removePackage = $packageOwned && (! $packagePresent || $stockService);
        if ($packagePresent && ! $removePackage) {
            $residue[] = ['package' => MetricsFootprint::ExporterPackage, 'reason' => $packageOwned ? 'operator_service' : 'no_install_record'];
        }

        $preserveFiles = [];
        foreach ($units as $index => $unit) {
            $observed = $live['unit-'.$index];
            $fragment = '/etc/systemd/system/'.$unit;
            $missing = ($observed['load_state'] ?? null) === 'not-found';
            $ours = $unit === $packageService ? $removePackage && $packagePresent
                : isset($owned[$fragment]) && ($observed['fragment_path'] ?? null) === $fragment && self::serviceOverrides($observed, $stockIncus) === [];
            if ($ours && ! $missing) {
                if ($stockIncus && in_array(self::IncusDropIn, self::serviceOverrides($observed, false) ?? [], true)) {
                    $steps['verify-incus-service-defaults'] ??= $verifyIncus;
                }
                $path = $unit === $packageService ? MetricsFootprint::ExporterDropIn : $fragment;
                if (isset($owned[$path])) {
                    $steps['verify-unit-file-'.$index] = self::step('file.read', ['path' => $path], ['sha256' => $owned[$path]]);
                }
                $steps['stop-unit-'.$index] = self::step('systemd.unit.ensure', [
                    'unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 30_000, 'reset_failed' => true,
                    'expected_identity' => array_intersect_key($observed, array_flip(['fragment_path', 'drop_in_paths'])),
                ]);
            } elseif (! $missing && ($unit !== $packageService || ! $stockService)) {
                $residue[] = ['unit' => $unit, 'reason' => 'operator_service'];
                $preserveFiles = [...$preserveFiles, ...match ($unit) {
                    $packageService => [],
                    MetricsFootprint::CadvisorService.'.service' => [$fragment, MetricsFootprint::CadvisorBinaryPath],
                    MetricsFootprint::FpmUnit => [$fragment, '/usr/local/bin/orbit-fpm-exporter', '/etc/orbit/service-metrics/fpm.yml'],
                    default => [...MetricsFootprint::ZfsFiles],
                }];
            }
        }

        foreach ($owned as $path => $digest) {
            if (in_array($path, $preserveFiles, true)) {
                $residue[] = ['path' => $path, 'reason' => 'operator_service_dependency'];
                continue;
            }
            $steps['delete-exporter-file-'.count($steps)] = self::step('file.delete_if_digest', ['path' => $path, 'sha256' => $digest]);
        }

        // Even when all the files are gone, a failed previous run may have left systemd's old configuration loaded.
        $steps['reload-systemd'] = self::step('systemd.manager.ensure', ['reloaded' => true, 'force' => true, 'budget_ms' => 30_000]);
        if ($packagePresent && ! $removePackage && $stockService && ($packaged['active_state'] ?? null) === 'active'
            && $packageOverrides === [MetricsFootprint::ExporterDropIn] && isset($owned[MetricsFootprint::ExporterDropIn])) {
            $remaining = array_diff(self::serviceOverrides($packaged, false) ?? [], [MetricsFootprint::ExporterDropIn]);
            if ($remaining !== []) {
                $steps['verify-incus-restart-defaults'] = $verifyIncus;
            }
            $steps['refresh-packaged-service'] = self::step('systemd.unit.ensure', [
                'unit' => $packageService, 'enabled' => false, 'try_restart' => true, 'from_invocation' => $packaged['invocation_id'], 'budget_ms' => 30_000,
                'expected_identity' => ['fragment_path' => $packaged['fragment_path'], 'drop_in_paths' => implode(' ', $remaining)],
            ]);
        }

        $steps = [...$steps, ...$this->restorePublication($member, $operationId, $pools, $caddy, $enabledService, $live)];
        $steps = [...$steps, ...$this->withdrawRules($member, $metrics, $live, $residue)];
        if ($removePackage) {
            if ($packagePresent) {
                $steps['remove-exporter-package'] = self::step('package.ensure', ['package' => MetricsFootprint::ExporterPackage, 'state' => 'absent']);
            }
            $steps['verify-exporter-package-absent'] = self::step('package.read', ['package' => MetricsFootprint::ExporterPackage], ['present' => false]);
        }

        return ['steps' => $steps, 'participants' => [$metrics->id], 'residue' => $residue];
    }

    /** @param array<string,mixed> $input
     * @param array<string,mixed> $prometheus
     * @return array<string,array<string,mixed>>
     */
    private function withdrawScrapes(Node $metrics, int $operationId, array $input, array $prometheus): array
    {
        $steps = RustMetricsExporterAdmission::prometheusSteps($metrics, $operationId, ValidatedData::string(data_get($input, 'runtime.configuration')), $prometheus);
        $address = ValidatedData::string($input['exporter_address']);
        $targets = array_map(static fn (int $port): string => '"'.$address.':'.$port.'"', [9100, 9102, 9103, 9114]);
        if ($steps === []) {
            $read = $this->worker->read($metrics->id, ['targets' => ['http.probe', ['url' => self::Targets, 'budget_ms' => 1000, 'answer' => 'body']]]);
            $active = json_decode(is_string($read['targets']['body'] ?? null) ? $read['targets']['body'] : '', true);
            $seen = data_get($active, 'data.activeTargets');
            if (! is_array($active) || ($active['status'] ?? null) !== 'success' || ! is_array($seen) || array_any($seen, static function (mixed $target) use ($targets): bool {
                $endpoint = data_get($target, 'discoveredLabels.__address__');

                return ! is_string($endpoint) || in_array('"'.$endpoint.'"', $targets, true);
            })) {
                $steps['reload-prometheus'] = RustMetricsExporterAdmission::signal($metrics);
            }
        }
        $steps['verify-scrape-withdrawal'] = ['node' => $metrics->id, ...self::step('http.probe', [
            'url' => self::Targets, 'budget_ms' => 60_000, 'contains' => ['"status":"success"', '"activeTargets":'], 'lacks' => $targets,
        ])];

        return $steps;
    }

    /**
     * @param  list<array<string,mixed>>  $pools
     * @param  array<string,mixed>  $enabled
     * @param  array<string,array<string,mixed>>  $live
     * @return array<string,array<string,mixed>>
     */
    private function restorePublication(Node $member, int $operationId, array $pools, mixed $caddy, array $enabled, array $live): array
    {
        $steps = [];
        foreach ($pools as $index => $pool) {
            if (($live['pool-main-'.$index]['state'] ?? null) !== 'present') {
                continue;
            }
            $php = ValidatedData::object($pool['php_runtime']);
            $user = ValidatedData::string($php['user']);
            $version = ValidatedData::string($php['version']);
            $root = "/etc/orbit/php-fpm/{$user}";
            $generated = $root.'/generated';
            $path = $generated.'/pool.conf';
            $key = ($live['pool-current-'.$index]['state'] ?? null) === 'present' ? 'pool' : 'initial_pool';
            $content = ValidatedData::string(ValidatedData::object($php['configuration'])[$key]);
            $digest = RustMetricsExporterAdmission::digest($live['pool-file-'.$index], $path);
            if ($digest === hash('sha256', $content)) {
                continue;
            }
            if (RustMetricsExporterAdmission::digest($live['pool-marker-'.$index], $root.'/orbit.identity') !== hash('sha256', ValidatedData::string($php['marker']))) {
                self::foreign($member, $path);
            }
            $steps['restore-pool-'.$index] = self::step('config.apply', RouteHostSteps::apply(RouteHostSteps::CaddyLock, "metrics-pool-{$operationId}-{$index}",
                [RouteHostSteps::file($path, $content, $digest, 'root', 'root', '0644')],
                [['kind' => 'php-fpm', 'version' => $version, 'fpm_config' => "{$generated}/php-fpm.conf", 'ini_scan_dir' => ["/etc/php/{$version}/fpm/conf.d", $generated]]],
                [['unit' => "orbit-{$user}-php{$version}-fpm.service", 'load' => 'reload']]));
        }

        if (isset($live['caddy'])) {
            $path = RouteHostSteps::Caddyfile;
            $digest = RustMetricsExporterAdmission::digest($live['caddy'], $path);
            $before = data_get($enabled, 'caddy.caddy.content');
            $after = data_get($caddy, 'content');
            if ($digest !== null && is_string($before) && is_string($after) && $before !== $after) {
                try {
                    $read = app(CaddyfileContentRead::class)->read($member->id, hrtime(true) / 1e9 + 4);
                } catch (EngineStepRefusal) {
                    RustMetricsExporterAdmission::unavailable([$member]);
                }
                if ($read['sha256'] !== $digest || $read['content'] === null) {
                    self::foreign($member, $path);
                }
                $body = $read['content'];
                try {
                    $content = CaddyfileGroups::withdraw($before, $after, $body, $member->id);
                } catch (EngineStepRefusal) {
                    self::foreign($member, $path);
                }
                if ($content !== $body) {
                    $steps['withdraw-caddy-metrics'] = self::step('config.apply', RouteHostSteps::caddy($content, $digest));
                }
            }
        }

        return $steps;
    }

    /**
     * @param  array<string,array<string,mixed>>  $live
     * @param  list<array<string,mixed>>  $residue
     * @param-out list<array<string,mixed>> $residue
     * @return array<string,array<string,mixed>>
     */
    private function withdrawRules(Node $member, Node $metrics, array $live, array &$residue): array
    {
        $rules = [
            $this->firewall->metricsExporter($member, $metrics), $this->firewall->metricsCadvisor($member, $metrics),
            $this->firewall->metricsService($member, $metrics, 'fpm', true), $this->firewall->metricsService($member, $metrics, 'fpm', false),
            $this->firewall->metricsService($member, $metrics, 'caddy', true), $this->firewall->metricsService($member, $metrics, 'caddy', false),
        ];
        $steps = [];
        $tagged = RouteExecutionProof::objects($live['firewall']['rules']);
        foreach ($rules as $index => $rule) {
            $shape = $rule->shape;
            $tuple = ['route' => false, 'action' => $shape->action, 'source' => $shape->source, 'destination' => $shape->destination,
                'interface_in' => $shape->inInterface, 'port' => $shape->port, 'protocol' => $shape->protocol, 'comment' => $shape->comment];
            foreach ($tagged as $row) {
                if (($row['comment'] ?? null) !== $shape->comment) {
                    continue;
                }
                if (count($row) === count($tuple) && array_all($tuple, static fn (mixed $value, string $key): bool => ($row[$key] ?? null) === $value)) {
                    $steps['withdraw-allow-'.$index] = self::step('ufw.ensure_rule', [...$tuple, 'ensure' => 'absent']);
                } else {
                    $residue[] = ['rule' => $shape->comment, 'reason' => 'rule_tuple_differs'];
                }
            }
        }
        foreach (RouteExecutionProof::objects($live['legacy-firewall']['rules']) as $row) {
            if (($row['action'] ?? null) === 'allow' && ($row['source'] ?? null) === $metrics->wireguard_ip
                && in_array($row['port'] ?? null, ['9100', '9102', '9103', '9114'], true)
                && ($row['protocol'] ?? null) === 'tcp') {
                $residue[] = ['rule' => $row, 'reason' => 'untagged_rule'];
            }
        }

        return $steps;
    }

    /**
     * @param  array<string,mixed>  $seen
     * @param  list<string>|null  $overrides
     */
    private static function stockPackageUnit(string $unit, array $seen, ?array $overrides): bool
    {
        return ($seen['load_state'] ?? null) === 'not-found' || (
            in_array($seen['fragment_path'] ?? null, ['/usr/lib/systemd/system/'.$unit, '/lib/systemd/system/'.$unit], true)
            && in_array($overrides, [[], [MetricsFootprint::ExporterDropIn]], true)
        );
    }

    /**
     * @param  array<string,mixed>  $seen
     * @return list<string>|null
     */
    private static function serviceOverrides(array $seen, bool $stockIncus): ?array
    {
        $raw = $seen['drop_in_paths'] ?? null;
        if (! is_string($raw)) {
            return null;
        }
        $paths = $raw === '' ? [] : explode(' ', $raw);

        return $stockIncus ? array_values(array_diff($paths, [self::IncusDropIn])) : $paths;
    }

    /** @return array{string,array<string,mixed>} */
    private static function file(string $path, ?int $length = null): array
    {
        return ['file.read', ['path' => $path, ...($length === null ? [] : ['content' => ['offset' => 0, 'length' => $length]])]];
    }

    /** @return array<string,mixed> */
    private static function effective(string $unit): array
    {
        return ['unit' => $unit, 'effective' => true, 'budget_ms' => 2000];
    }

    /**
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>|null  $expect
     * @return array<string,mixed>
     */
    private static function step(string $action, array $input, ?array $expect = null): array
    {
        return ['action' => $action, 'input' => $input, ...($expect === null ? [] : ['receipt_expect' => $expect])];
    }

    private static function foreign(Node $member, string $path): never
    {
        throw new ResourceOperationException('metrics.exporter_footprint_foreign', "{$path} on {$member->name} cannot be matched to Orbit's publication.",
            409, details: ['node_id' => $member->id, 'path' => $path]);
    }
}
