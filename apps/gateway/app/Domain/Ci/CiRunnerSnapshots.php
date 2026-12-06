<?php

declare(strict_types=1);

namespace App\Domain\Ci;

use App\Data\Ci\CiJobListData;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;

/**
 * The last collected CI runner view inputs. One Gateway record per source keeps the data and its errors together.
 *
 * @phpstan-import-type CiNodeRunnerStates from \App\Infrastructure\Metrics\PrometheusCiRunnerStates
 */
final readonly class CiRunnerSnapshots
{
    public const string GitHubUnavailable = 'github.unavailable';

    private const string RunnersKey = 'ci.runners.prometheus';

    private const string JobsKey = 'ci.runners.github';

    public function __construct(private SettingRepository $settings) {}

    /** @return array<string, CiNodeRunnerStates> */
    public function runnerStates(): array
    {
        $json = $this->settings->get(new SettingScope(SettingScopeType::Gateway), self::RunnersKey);

        $stored = $json === null ? null : json_decode($json, true);
        $states = [];

        foreach (is_array($stored) ? $stored : [] as $name => $state) {
            if (self::isRunnerState($state)) {
                $states[(string) $name] = $state;
            }
        }

        return $states;
    }

    /** @param array<string, CiNodeRunnerStates> $states */
    public function storeRunnerStates(array $states): void
    {
        $this->settings->put(new SettingScope(SettingScopeType::Gateway), self::RunnersKey, json_encode($states, JSON_THROW_ON_ERROR | JSON_INVALID_UTF8_SUBSTITUTE));
    }

    /** @return array{observed_at: ?string, data: CiJobListData} */
    public function githubJobs(): array
    {
        $json = $this->settings->get(new SettingScope(SettingScopeType::Gateway), self::JobsKey);
        $stored = $json === null ? null : json_decode($json, true);

        if (! is_array($stored) || ! is_array($stored['data'] ?? null)) {
            return ['observed_at' => null, 'data' => new CiJobListData(self::GitHubUnavailable, [], [])];
        }

        return [
            'observed_at' => is_string($stored['observed_at'] ?? null) ? $stored['observed_at'] : null,
            'data' => CiJobListData::from($stored['data']),
        ];
    }

    public function storeGitHubJobs(?string $observedAt, CiJobListData $jobs): void
    {
        $this->settings->put(new SettingScope(SettingScopeType::Gateway), self::JobsKey, json_encode([
            'observed_at' => $observedAt,
            'data' => $jobs->toArray(),
        ], JSON_THROW_ON_ERROR | JSON_INVALID_UTF8_SUBSTITUTE));
    }

    /** @phpstan-assert-if-true CiNodeRunnerStates $state */
    private static function isRunnerState(mixed $state): bool
    {
        if (! is_array($state) || ! array_key_exists('observed_at', $state)
            || ($state['observed_at'] !== null && ! is_int($state['observed_at']))
            || ! is_bool($state['read_ok'] ?? null) || ! is_array($state['runners'] ?? null)) {
            return false;
        }

        foreach ($state['runners'] as $runner) {
            if (! is_array($runner) || ! is_string($runner['state'] ?? null) || ! is_string($runner['service'] ?? null)
                || ! is_bool($runner['busy'] ?? null) || ! array_key_exists('version', $runner)
                || ($runner['version'] !== null && ! is_string($runner['version']))) {
                return false;
            }
        }

        return true;
    }
}
