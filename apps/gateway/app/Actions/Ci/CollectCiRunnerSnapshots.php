<?php

declare(strict_types=1);

namespace App\Actions\Ci;

use App\Data\Ci\CiJobData;
use App\Data\Ci\CiJobListData;
use App\Data\Ci\CiRepositoryData;
use App\Domain\Ci\CiRunnerSnapshots;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\GitHub\GitHubActionsJobs;
use App\Infrastructure\GitHub\GitHubActionsUnavailable;
use App\Infrastructure\Metrics\PrometheusCiRunnerStates;
use App\Infrastructure\Processes\CommandDeadline;
use Carbon\CarbonImmutable;

final readonly class CollectCiRunnerSnapshots
{
    public function __construct(
        private CiRunnerSnapshots $snapshots,
        private PrometheusCiRunnerStates $runners,
        private GitHubActionsJobs $github,
        private CommandDeadline $deadline,
    ) {}

    public function prometheus(): void
    {
        $previous = $this->snapshots->runnerStates();
        $states = $this->runners->states() ?? [];

        // An unsuccessful Node scrape may still include samples. Keep only runners from a successful read.
        foreach ($states as $name => $state) {
            if (! $state['read_ok']) {
                $states[$name]['runners'] = [];
            }
        }

        foreach ($previous as $name => $state) {
            if (! ($states[$name]['read_ok'] ?? false)) {
                $states[$name] = [...$state, 'read_ok' => false];
            }
        }

        $this->snapshots->storeRunnerStates($states);
    }

    public function github(): void
    {
        $observedAt = CarbonImmutable::now()->utc();
        $previous = $this->snapshots->githubJobs();
        $last = $previous['data'];

        try {
            $fresh = $this->deadline->within(50.0, $this->github->read(...));
        } catch (GitHubActionsUnavailable|ResourceOperationException) {
            $fresh = new CiJobListData(CiRunnerSnapshots::GitHubUnavailable, [], []);
        }

        if ($fresh->github_error_code !== null) {
            $this->snapshots->storeGitHubJobs($previous['observed_at'], new CiJobListData(
                $fresh->github_error_code, $last->repositories, $last->jobs,
            ));

            return;
        }

        $failed = array_filter($fresh->repositories, static fn (CiRepositoryData $repo): bool => $repo->error_code !== null);
        $error = $failed !== [] && count($failed) === count($fresh->repositories) ? CiRunnerSnapshots::GitHubUnavailable : null;
        $incomplete = array_flip(array_column(array_filter(
            $fresh->repositories,
            static fn (CiRepositoryData $repo): bool => $repo->error_code !== null || $repo->truncated,
        ), 'repository'));
        $jobs = array_column($fresh->jobs, null, 'job_id');
        $since = $observedAt->subHours(GitHubActionsJobs::WindowHours)->toIso8601ZuluString();

        foreach ($last->jobs as $job) {
            if (isset($incomplete[$job->repository]) && ($error !== null || $job->created_at >= $since)) {
                $jobs[$job->job_id] ??= $job;
            }
        }

        $jobs = array_values($jobs);
        usort($jobs, static fn (CiJobData $a, CiJobData $b): int => [$b->created_at, $b->job_id] <=> [$a->created_at, $a->job_id]);
        $this->snapshots->storeGitHubJobs(
            $failed === [] ? $observedAt->toIso8601ZuluString() : $previous['observed_at'],
            new CiJobListData($error, $fresh->repositories, $jobs),
        );
    }
}
