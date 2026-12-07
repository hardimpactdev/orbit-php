<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Actions\Ci\CollectCiRunnerSnapshots;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Cache;

final class CollectCiRunnerStatesCommand extends Command
{
    public const string Name = 'ci:collect-runner-states';

    #[\Override]
    protected $signature = self::Name;

    #[\Override]
    protected $description = 'Collect CI runner states from Prometheus.';

    #[\Override]
    protected $hidden = true;

    public function handle(CollectCiRunnerSnapshots $collector): int
    {
        Cache::lock(self::Name, 60)->get($collector->prometheus(...));

        return self::SUCCESS;
    }
}
