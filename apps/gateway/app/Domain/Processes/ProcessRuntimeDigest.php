<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use Illuminate\Encryption\Encrypter;
use SensitiveParameter;

/** Match the Gateway Rust derivation in process_admission/digest.rs. */
final class ProcessRuntimeDigest
{
    public static function spec(#[SensitiveParameter] string $json): string
    {
        return self::make('docker-spec', $json);
    }

    public static function environmentPath(int $process, #[SensitiveParameter] string $content): string
    {
        return '/etc/orbit/processes/'.$process.'/'.self::make('environment-file', $content).'.env';
    }

    private static function make(string $purpose, #[SensitiveParameter] string $content): string
    {
        $key = hash_hmac('sha256', 'orbit:process:'.$purpose.':v1', app(Encrypter::class)->getKey(), true);

        return hash_hmac('sha256', $content, $key);
    }
}
