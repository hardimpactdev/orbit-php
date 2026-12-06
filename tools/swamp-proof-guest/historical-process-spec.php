<?php

declare(strict_types=1);

// Proof only. Return the old label for the runner's synthetic Docker fixture.
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessTargetResolver;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Contracts\Console\Kernel;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$process = Process::query()->where('name', 'pc-docker-historical')->findOrFail((int) ($argv[1] ?? 0));
$target = app(ProcessTargetResolver::class)->forInstallation($process);

if ($process->owner_type !== Node::class || $target->node->name !== 'app-dev'
    || $process->runtime !== ProcessRuntime::Docker
    || ($process->runtime_config['environment'] ?? null) !== ['PC_PROOF_VALUE' => 'historical-fixture']) {
    throw new RuntimeException('Expected the synthetic Docker proof Process on app-dev');
}

echo app(DockerProcessRenderer::class)->legacySpecHash($process, $target)."\n";
