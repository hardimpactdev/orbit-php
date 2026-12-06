<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Actions\Ci\CollectCiRunnerSnapshots;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Cache;

final class CollectCiRunnerJobsCommand extends Command
{
    public const string Name = 'ci:collect-runner-jobs';

    #[\Override]
    protected $signature = self::Name;

    #[\Override]
    protected $description = 'Collect CI runner jobs from GitHub Actions.';

    #[\Override]
    protected $hidden = true;

    public function handle(CollectCiRunnerSnapshots $collector): int
    {
        Cache::lock(self::Name, 120)->get($collector->github(...));

        return self::SUCCESS;
    }
}
