<?php

declare(strict_types=1);

namespace App\Actions\Analytics;

use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Analytics\RustAnalyticsUpdate;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Support\Facades\DB;

final readonly class AdmitAnalyticsUpdateAction
{
    public function __construct(
        private DockerProcessRenderer $docker,
        private ProcessTargetResolver $targets,
        private AnalyticsRoleSettingsRepository $settings,
    ) {}

    public function execute(string $version): Operation
    {
        return DB::transaction(fn (): Operation => $this->admit($version));
    }

    private function admit(string $version): Operation
    {
        if (($existing = app(OperationIdempotency::class)->replay(RustAnalyticsUpdate::Kind)) !== null) {
            return $existing;
        }
        $assignment = NodeRole::query()->where('role', RoleName::Analytics)->where('status', LifecycleStatus::Active)->with('node')->first();
        if (! $assignment instanceof NodeRole) {
            throw new ResourceOperationException('analytics.role_missing', 'No Node has an active analytics role.', 409);
        }
        $node = $assignment->node;
        $process = Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
            ->where('name', PlausibleProcess::NAME)->where('runtime', ProcessRuntime::Docker)->first();
        if (! $process instanceof Process) {
            throw new ResourceOperationException('analytics.runtime_missing', 'The analytics role has no Plausible Process.', 409);
        }
        if ($process->desired_state !== DesiredProcessState::Running) {
            throw new ResourceOperationException('analytics.runtime_stopped', 'Start the Plausible Process before updating its version.', 409);
        }
        RustAnalyticsUpdate::assertAvailable($node->id, $process->id);
        $target = $this->targets->forInstallation($process);
        $before = $this->docker->containerInput($process, $target);
        unset($before['environment']);
        $before += ['process_id' => $process->id, 'container' => $this->docker->containerName($process),
            'desired' => 'running', 'spec' => $this->docker->specHash($process, $target)];
        $changed = clone $process;
        $changed->runtime_config = [...$process->runtime_config, 'image' => PlausibleProcess::IMAGE.':v'.$version,
            'command' => PlausibleProcess::Startup,
            'volumes' => array_values(array_filter($before['mounts'],
                static fn (array $volume): bool => $volume['source'] !== '/usr/local/bin/orbit-agent'
                    && $volume['target'] !== '/usr/local/bin/orbit-agent'))];
        $after = $this->docker->containerInput($changed, $target);
        unset($after['environment']);

        $input = ['version' => $version, 'assignment_id' => $assignment->id, 'process_id' => $process->id,
            'before' => $before, 'after' => [...$after, 'process_id' => $process->id, 'container' => $before['container'], 'desired' => 'running', 'spec' => $this->docker->specHash($changed, $target)],
            'health_url' => 'http://'.$target->node->wireguard_ip.':'.PlausibleProcess::PORT.'/api/health',
            'previous_version' => $this->settings->version($node)];
        $rust = app(RustAnalyticsUpdate::class);
        $plan = $rust->plan($target->node, $input);
        if ($plan === null) {
            throw new ResourceOperationException('analytics.executor_unavailable', 'The Gateway executor cannot run this analytics update.', 409);
        }

        return $rust->admit($node, $process, $input, $plan);
    }
}
