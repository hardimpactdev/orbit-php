<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Domain;

use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use Carbon\CarbonImmutable;
use JsonException;

/** The stored setup, encrypted, and the outcome of the last sync. */
final readonly class VaultSettings
{
    private const string Configuration = 'vault.configuration';

    private const string LastSyncedAt = 'vault.last_synced_at';

    private const string LastVerifiedAt = 'vault.last_verified_at';

    private const string LastError = 'vault.last_error';

    private const string InstallationId = 'vault.installation_id';

    public function __construct(private SettingRepository $settings) {}

    public function configuration(): ?VaultConfiguration
    {
        return $this->decodeConfiguration($this->settings->get($this->scope(), self::Configuration));
    }

    private function decodeConfiguration(?string $stored): ?VaultConfiguration
    {
        if ($stored === null) {
            return null;
        }

        try {
            $decoded = json_decode($stored, true, 4, JSON_THROW_ON_ERROR);
        } catch (JsonException) {
            return null;
        }

        return is_array($decoded) ? VaultConfiguration::fromStoredArray($decoded) : null;
    }

    public function put(VaultConfiguration $configuration): void
    {
        $this->settings->put(
            $this->scope(),
            self::Configuration,
            json_encode($configuration->toStoredArray(), JSON_THROW_ON_ERROR),
            SettingValueProtection::Secret,
        );
    }

    public function clear(): void
    {
        foreach ([self::Configuration, self::LastSyncedAt, self::LastVerifiedAt, self::LastError] as $key) {
            $this->settings->delete($this->scope(), $key);
        }
    }

    /** The installation ID the Rust sync marks every item with, made at the first setup or sync and kept across a teardown. */
    public function installationId(): ?string
    {
        return $this->settings->get($this->scope(), self::InstallationId);
    }

    public function lastSyncedAt(): ?string
    {
        return $this->settings->get($this->scope(), self::LastSyncedAt);
    }

    public function lastVerifiedAt(): ?CarbonImmutable
    {
        $stored = $this->settings->get($this->scope(), self::LastVerifiedAt);

        return $stored === null ? null : CarbonImmutable::parse($stored);
    }

    public function forgetVerification(): void
    {
        $this->settings->delete($this->scope(), self::LastVerifiedAt);
    }

    public function recordVerified(CarbonImmutable $at): void
    {
        $this->settings->put($this->scope(), self::LastVerifiedAt, $at->toIso8601ZuluString());
    }

    public function recordSuccess(CarbonImmutable $at): void
    {
        $this->settings->put($this->scope(), self::LastSyncedAt, $at->toIso8601ZuluString());
        $this->settings->delete($this->scope(), self::LastError);
    }

    public function recordError(string $code, string $message): void
    {
        $this->settings->put(
            $this->scope(),
            self::LastError,
            json_encode(['code' => $code, 'message' => $message], JSON_THROW_ON_ERROR),
        );
    }

    /**
     * The sources the last sync skipped because Orbit does not own their item alone (`vault.items_skipped`). They stay out of
     * `pending`, so the scheduler does not retry them every minute; the hourly check runs them again.
     *
     * @return list<string>
     */
    public function skippedSources(?string $code = null): array
    {
        $decoded = json_decode((string) $this->settings->get($this->scope(), self::LastError), true);
        if (! is_array($decoded) || ($decoded['code'] ?? null) !== 'vault.items_skipped' || ! is_array($decoded['items'] ?? null)) {
            return [];
        }

        return array_values(array_filter(array_map(static fn (mixed $item): mixed => is_array($item)
            && ($code === null || ($item['error_code'] ?? null) === $code) ? ($item['source'] ?? null) : null,
            $decoded['items']), is_string(...)));
    }

    /** Records a skipped scheduled sync once: a repeat of the same code and message changes nothing. */
    public function recordErrorOnce(string $code, string $message): void
    {
        if ($this->lastError() !== ['code' => $code, 'message' => $message]) {
            $this->recordError($code, $message);
        }
    }

    /** @return array{code: string, message: string}|null */
    public function lastError(): ?array
    {
        $stored = $this->settings->get($this->scope(), self::LastError);

        if ($stored === null) {
            return null;
        }

        $decoded = json_decode($stored, true);

        return is_array($decoded) && is_string($decoded['code'] ?? null) && is_string($decoded['message'] ?? null)
            ? ['code' => $decoded['code'], 'message' => $decoded['message']]
            : null;
    }

    private function scope(): SettingScope
    {
        return new SettingScope(SettingScopeType::Gateway);
    }
}
