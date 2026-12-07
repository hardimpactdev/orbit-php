<?php

declare(strict_types=1);

use App\Domain\AppDev\RuntimeConvergenceException;
use App\Domain\Instances\DevelopmentSourceProfile;
use App\Domain\Instances\InstanceCloneProjection;
use App\Models\Operation;

/** The profile the Rust clone reads on the target after its checkout, as the projection classifies it. */
function cloneProfile(string $type, array $composer, array $entry, bool $skip = false): DevelopmentSourceProfile
{
    $operation = new Operation;
    $operation->input = ['direct_provisioning' => ['project_type' => $type, 'skip_profile' => $skip]];
    $projection = app(InstanceCloneProjection::class);

    return (fn (): DevelopmentSourceProfile => $this->profile($operation, ['composer' => $composer, 'entry' => $entry]))->call($projection);
}

function composerRead(string $json): array
{
    return ['state' => 'present', 'type' => 'file', 'size' => strlen($json), 'base64' => base64_encode($json)];
}

it('classifies a cloned Laravel app from its composer.json and artisan', function (): void {
    $profile = cloneProfile('laravel-app', composerRead('{"require":{"php":"^8.4","laravel/framework":"^12.0"}}'), ['state' => 'present', 'type' => 'file']);

    expect($profile->laravel)->toBeTrue()
        ->and($profile->phpVersion)->toBeString();
});

it('takes no profile when neither composer.json nor the entry point exists', function (): void {
    $profile = cloneProfile('laravel-app', ['state' => 'absent'], ['state' => 'absent']);

    expect($profile->laravel)->toBeFalse()
        ->and($profile->phpVersion)->toBeNull();
});

it('takes no profile for a monorepo, whatever its files', function (): void {
    expect(cloneProfile('monorepo', ['state' => 'absent'], ['state' => 'present', 'type' => 'file'], skip: true)->phpVersion)->toBeNull();
});

it('refuses an entry point without composer.json, a link, or a composer.json larger than the read range', function (array $composer, array $entry, string $code): void {
    expect(fn () => cloneProfile('laravel-app', $composer, $entry))
        ->toThrow(fn (RuntimeConvergenceException $refusal) => expect($refusal->errorCode)->toBe($code));
})->with([
    'entry point only' => [['state' => 'absent'], ['state' => 'present', 'type' => 'file'], 'app-dev.source_metadata_unsafe'],
    'composer.json is a link' => [['state' => 'present', 'type' => 'symlink'], ['state' => 'absent'], 'app-dev.source_metadata_unsafe'],
    'larger than the range' => [['state' => 'present', 'type' => 'file', 'size' => 40000, 'base64' => base64_encode('{}')], ['state' => 'absent'], 'app-dev.source_metadata_unsafe'],
    'artisan as a link' => [composerRead('{"require":{"laravel/framework":"^12.0"}}'), ['state' => 'present', 'type' => 'symlink'], 'app-dev.laravel_source_invalid'],
    'unsupported PHP' => [composerRead('{"require":{"php":"^5.6"}}'), ['state' => 'absent'], 'app-dev.php_version_unsupported'],
]);
