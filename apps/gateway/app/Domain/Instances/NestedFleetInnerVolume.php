<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\InstanceRuntime;
use App\Models\Node;

/**
 * The inner volume of a nested-fleet Instance (docs/reference/development-containers.md#the-inner-volume): one custom btrfs volume
 * per Instance on the Node's pool, attached as the disk `inner-pool`, which holds the inner Incus pool. A runtime records its name in
 * `inner_volume`: a new nested-fleet default, an existing default after its conversion (InstanceInnerVolumeCommand), and each copy
 * of such a default, which copies the volume from the default's seed. A runtime without it (Instance 2454 before its conversion, and
 * its copies) keeps the directory pool, and no step makes, snapshots or checks a volume for it.
 * This is the one place that names the volume's keys: the create writes them and the start guard requires exactly them.
 */
final readonly class NestedFleetInnerVolume
{
    public const string Device = 'inner-pool';

    public const string Path = '/srv/inner-pool';

    /** The inner Incus pool on the volume. */
    public const string InnerPool = 'inner';

    public const string InnerPoolSource = self::Path.'/pool';

    /**
     * `security.shifted` keeps a copy from shifting the volume file by file to its new ID map; the mount options let the inner Incus
     * delete its own subvolumes and give freed blocks back to the pool.
     *
     * @var array<string, string>
     */
    private const array ZfsConfig = [
        'zfs.block_mode' => 'true',
        'block.filesystem' => 'btrfs',
        'block.mount_options' => 'user_subvol_rm_allowed,discard',
        'security.shifted' => 'true',
    ];

    public function __construct(private RustReceiptPlan $reads) {}

    /** The volume's name for a runtime that has one, a nested-fleet default or its copy, from its container name `instance-<id>`. */
    public static function name(string $containerName): string
    {
        return 'inner-'.substr($containerName, strlen('instance-'));
    }

    /**
     * The intent's `container.inner_volume`, using the target Node's current pool driver.
     *
     * @return array{name: string, pool: string, size: string, config: array<string, string>, device: string, path: string,
     *     inner_pool: array{name: string, source: string}}
     */
    public function intent(int $nodeId, string $name): array
    {
        $pool = InstanceHostIntent::Pool;
        $read = $this->reads->read($nodeId, ['pool' => ['incus.pool.read', ['pool' => $pool, 'timeout_ms' => 3_000]]]);
        $driver = $read['pool']['driver'] ?? null;
        if (! is_string($driver) || $driver === '') {
            throw new ResourceOperationException('instance.host_unavailable', "The Node's Incus storage pool [{$pool}] could not be read.", 409);
        }

        // A Btrfs subvolume already supplies the filesystem. Zero avoids the qgroup limit that a nested Node cannot set.
        // The fleet Node's Btrfs mount is already ID-mapped. Incus must shift the private volume on disk there.
        [$size, $config] = match ($driver) {
            'zfs' => ['30GiB', self::ZfsConfig],
            'btrfs' => ['0GiB', ['security.shifted' => ContainerNodes::fleetNode(Node::query()->findOrFail($nodeId)) ? 'false' : 'true']],
            default => throw new ResourceOperationException('instance.pool_driver_unsupported', 'Nested fleet inner volumes require a ZFS or Btrfs Incus pool.', 409),
        };

        return ['name' => $name, 'pool' => $pool, 'size' => $size, 'config' => $config,
            'device' => self::Device, 'path' => self::Path, 'inner_pool' => ['name' => self::InnerPool, 'source' => self::InnerPoolSource]];
    }

    /**
     * The `inner-pool` device as the start guard allows it, or none.
     *
     * @return array<string, array<string, string>>
     */
    public static function allowedDevice(InstanceRuntime $runtime): array
    {
        $name = $runtime->inner_volume;

        return $name === null ? [] : [self::Device => ['type' => 'disk', 'pool' => InstanceHostIntent::Pool, 'source' => $name, 'path' => self::Path]];
    }
}
