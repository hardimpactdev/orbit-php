<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;

/**
 * Whether Orbit installed a Node's `prometheus-node-exporter`. An exporter enable records it only when its own install step
 * ran, which admission plans only for an absent package; a disable removes the package only while the record is set, so an
 * operator's own exporter stays.
 */
final readonly class ExporterPackageOwnership
{
    public const string KEY = 'metrics.exporter.package_installed';

    public function __construct(private SettingRepository $settings) {}

    public function owns(int $nodeId): bool
    {
        return $this->settings->get(self::scope($nodeId), self::KEY) === 'orbit';
    }

    public function record(int $nodeId): void
    {
        $this->settings->put(self::scope($nodeId), self::KEY, 'orbit');
    }

    public function forget(int $nodeId): void
    {
        $this->settings->delete(self::scope($nodeId), self::KEY);
    }

    private static function scope(int $nodeId): SettingScope
    {
        return new SettingScope(SettingScopeType::Node, $nodeId);
    }
}
