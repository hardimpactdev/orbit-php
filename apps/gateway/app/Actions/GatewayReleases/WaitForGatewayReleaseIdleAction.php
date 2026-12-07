<?php

declare(strict_types=1);

namespace App\Actions\GatewayReleases;

use App\Domain\GatewayReleases\GatewayReleaseException;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Sleep;

/** The release's pre-load DB guard, called by Swamp while the old Horizon still works. */
final readonly class WaitForGatewayReleaseIdleAction
{
    /** SQL LIKE patterns: Instance lifecycle work, all deploy variants, and every Conn and Process kind. */
    public const array BlockingKindPatterns = ['instance.node_service_detach', 'instance.mail_update', 'instance.sleep', 'instance.wake', 'instance.start', 'instance.server_switch', 'instance.connection_environment', 'instance.create', 'instance.complete', 'instance.deploy%', 'instance.migrate', 'instance.clone', 'instance.destroy', 'instance.unregister', 'instance.restore', 'conn.%', 'process.%'];

    /** Inputs that an earlier release cannot safely resume. */
    private const array IncompatibleKindPatterns = [
        'firewall.remove',
        'firewall.migrate',
        'metrics.enable',
        'metrics.exporter_enable',
        'metrics.exporter_disable',
        'node.remove',
    ];

    public const int WaitSeconds = 600;

    public const int PollSeconds = 5;

    public function execute(bool $inputCompatibilityOnly = false): void
    {
        $patterns = $inputCompatibilityOnly ? self::IncompatibleKindPatterns : [...self::IncompatibleKindPatterns, ...self::BlockingKindPatterns];
        $deadline = now()->addSeconds(self::WaitSeconds);
        while (($ids = $this->blockingIds($patterns)) !== []) {
            if (now()->greaterThanOrEqualTo($deadline)) {
                throw new GatewayReleaseException('idle', 'gateway.release_busy',
                    'Active Operations after '.self::WaitSeconds.' seconds: '.implode(', ', $ids), phase: ['operation_ids' => $ids]);
            }
            Sleep::for(min(self::PollSeconds, now()->diffInSeconds($deadline, false)))->seconds();
        }
    }

    /**
     * @param  list<string>  $patterns
     * @return list<int>
     */
    private function blockingIds(array $patterns): array
    {
        return ValidatedData::integerList(Operation::query()->whereIn('status', [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting])
            ->where(function (Builder $query) use ($patterns): void {
                foreach ($patterns as $pattern) {
                    $query->orWhere('kind', 'like', $pattern);
                }
            })->orderBy('id')->pluck('id')->all());
    }
}
