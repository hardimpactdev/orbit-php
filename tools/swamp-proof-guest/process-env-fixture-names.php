<?php

declare(strict_types=1);

use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeDigest;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

// This proof input has the systemd marker and no environment values. The HMAC key stays in the Gateway.
$process = Process::query()->findOrFail((int) ($argv[1] ?? 0));
if ($process->owner_type !== Node::class || $process->runtime !== ProcessRuntime::Systemd
    || ! in_array($process->name, ['proof-systemd-stale-env', 'proof-partial'], true)) {
    throw new RuntimeException('Expected a synthetic systemd Process for the destroy proof.');
}
$content = "# Orbit Process {$process->id}\n";
echo json_encode([
    hash('sha256', $content).'.env',
    basename(ProcessRuntimeDigest::environmentPath($process->id, $content)),
], JSON_THROW_ON_ERROR);
