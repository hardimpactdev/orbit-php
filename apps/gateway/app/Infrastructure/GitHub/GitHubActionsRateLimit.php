<?php

declare(strict_types=1);

namespace App\Infrastructure\GitHub;

use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\Cache;

/** The shared cooldown for the CI runner collector's GitHub reads. */
final class GitHubActionsRateLimit
{
    private const string Key = 'orbit:ci-runners:github-rate-limit';

    /** @var array{until: int, attempts: int}|null */
    private ?array $state;

    public function __construct()
    {
        $state = Cache::get(self::Key);
        $this->state = is_array($state) && is_int($state['until'] ?? null) && is_int($state['attempts'] ?? null)
            ? ['until' => $state['until'], 'attempts' => $state['attempts']]
            : null;
    }

    public function check(): void
    {
        if (($this->state['until'] ?? 0) > now()->getTimestamp()) {
            throw new GitHubActionsUnavailable(rateLimited: true);
        }
    }

    public function observe(Response $response, bool $limited): void
    {
        $exhausted = $response->header('x-ratelimit-remaining') === '0';
        if (! $limited && ! $exhausted) {
            return;
        }

        $now = now()->getTimestamp();
        $reset = $response->header('x-ratelimit-reset');
        $retry = $response->header('retry-after');
        $delay = max(
            $exhausted && ctype_digit($reset) ? (int) $reset - $now : 0,
            ctype_digit($retry) ? (int) $retry : 0,
        );
        $attempts = min(6, ($this->state['attempts'] ?? 0) + 1);
        $delay = $delay > 0 ? $delay : 60 * (2 ** ($attempts - 1));
        $this->state = ['until' => $now + $delay, 'attempts' => $attempts];
        Cache::put(self::Key, $this->state, $delay + 3600);
    }
}
