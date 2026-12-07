<?php

declare(strict_types=1);

namespace App\Jobs\Instances;

use App\Domain\Gateway\GatewayQueue;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceAgentInstructions;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\PhpSymbolIndexRefresh;
use App\Domain\Instances\Power\InstanceSleep;
use App\Domain\Instances\Power\InstanceStart;
use App\Domain\Instances\Power\InstanceWake;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\Project;
use App\Support\ValidatedData;
use DateTimeInterface;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Foundation\Queue\Queueable;
use Throwable;

/**
 * Brings a Project's container default's seed to its current agent instructions, which every new copy inherits
 * (docs/reference/development-containers.md#agent-instructions). A Documents change, a Documents removal, the extension's switch, a
 * first seed and the scheduler's sweep dispatch it. It converges: it compares the folder and links that the instructions render with
 * the digest that the default's current seed snapshot holds (`seed_agent_digest`, recorded by the run that took it), and is done only
 * when they are equal. Otherwise it starts the seed refresh (PhpSymbolIndexRefresh with `seedRefresh`: no fetch, checkout, clean or
 * deploy step, at the seed's commit) and checks again after it. A sleeping default is woken once through the wake path; if that wake
 * ends without succeeding, the job stops waking it until a later wake, start, deploy or other lifecycle run succeeds or the rendered
 * instructions change. A stopped default that is not asleep, a non-busy admission refusal and instructions that break a limit stop
 * without rechecking. A busy default, a failed refresh on a running default and a read that failed for a while are tried again later.
 * Every dispatch runs: none is dropped as a duplicate, so an edit after a run's read always gets its own pass.
 */
final class RefreshDefaultAgentInstructions implements ShouldQueue
{
    use Queueable;

    /** How long a pass waits before it checks again: for a busy default, a running refresh or a failed read. */
    public const int RecheckSeconds = 60;

    /** Transient 409 refusals that mean another Operation raced admission and may settle shortly. */
    private const array BusyRefusals = ['instance.lifecycle_busy', 'operation.target_busy'];

    /** Terminal succeeded lifecycle kinds after a failed wake that prove the default became runnable again. */
    private const array WakeRecoveryKinds = [
        InstanceWake::Kind,
        InstanceStart::Kind,
        InstanceSleep::Kind,
        OperationKinds::InstanceDeploy,
        'instance.create',
        'instance.migrate',
        'instance.restore',
    ];

    public function __construct(public readonly int $projectId)
    {
        $this->onConnection(GatewayQueue::Connection)->onQueue(GatewayQueue::Operations->value);
        $this->afterCommit();
    }

    public function retryUntil(): DateTimeInterface
    {
        return now()->addHours(6);
    }

    /** @return list<int> */
    public function backoff(): array
    {
        return [self::RecheckSeconds, 2 * self::RecheckSeconds, 5 * self::RecheckSeconds];
    }

    public function handle(InstanceAgentInstructions $instructions, PhpSymbolIndexRefresh $refresh): void
    {
        $project = Project::query()->find($this->projectId);
        $default = $project === null ? null : Instance::query()->where('project_id', $project->id)->where('name', DefaultInstanceName::Name)->first();
        $runtime = $default?->runtime()->first();
        if ($project === null || ! $default instanceof Instance || $runtime === null) {
            return;
        }
        try {
            $wanted = self::digest(self::items($instructions->intent($project, $instructions->read($project))));
        } catch (ResourceOperationException $refused) {
            // Instructions over a limit, or not text: the last good seed stays until the Documents are fixed, which dispatches again.
            if (in_array($refused->errorCode, ['projects.agent_instructions_too_large', 'projects.agent_instructions_invalid'], true)) {
                return;
            }
            $this->release(self::RecheckSeconds);

            return;
        } catch (Throwable) {
            // The store did not answer: the edit stays committed and reaches the seed once it does.
            $this->release(self::RecheckSeconds);

            return;
        }
        if ($runtime->seed_commit !== null && $runtime->seed_agent_digest === $wanted) {
            if ($runtime->seed_agent_wake_digest !== null) {
                InstanceRuntime::query()->whereKey($runtime->id)->update(['seed_agent_wake_digest' => null]);
            }

            return;
        }
        // A default without a seed yet, or one busy with another lifecycle run: check again after it settles.
        if ($runtime->seed_commit === null || Operation::query()->where('target_type', OperationKinds::InstanceTarget)->where('target_id', $default->id)
            ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            $this->release(self::RecheckSeconds);

            return;
        }
        if ($default->status !== InstanceState::Active) {
            return;
        }
        // A sleeping default supplies copies from its seed too: the refresh wakes it through the wake path and checks again once it runs.
        // A stopped default that is not asleep cannot be woken here; stop instead of rechecking 409s every minute.
        if ($runtime->power_state !== InstanceRuntimePowerState::Running) {
            if (InstanceSleep::asleep($default, $runtime) === null || self::wakeHeld($default, $runtime, $wanted)) {
                return;
            }
            try {
                $wake = app(InstanceWake::class)->start($default, self::Trigger, null);
            } catch (ResourceOperationException $refused) {
                if ($refused->status !== 409) {
                    throw $refused;
                }
                if (in_array($refused->errorCode, self::BusyRefusals, true)) {
                    $this->release(self::RecheckSeconds);
                }

                return;
            }
            if ($wake->triggered_by === self::Trigger) {
                InstanceRuntime::query()->whereKey($runtime->id)->update(['seed_agent_wake_digest' => $wanted]);
            }
            if ($wake->status->terminal() && $wake->status !== OperationStatus::Succeeded) {
                return;
            }
            $this->release(self::RecheckSeconds);

            return;
        }
        try {
            $refresh->start($default, self::Trigger, null, seedRefresh: true);
        } catch (ResourceOperationException $refused) {
            if ($refused->status !== 409) {
                throw $refused;
            }
            if (in_array($refused->errorCode, self::BusyRefusals, true)) {
                $this->release(self::RecheckSeconds);
            }

            return;
        }
        // Done only when the seed holds the render: check again after the refresh settles, failed or not.
        $this->release(self::RecheckSeconds);
    }

    /**
     * Whether a previous `agent-instructions` wake already failed for this render without a later recovery. A later succeeded
     * wake, start, deploy, sleep, create, migrate or restore, or a change in the rendered instructions digest, lifts the hold.
     */
    private static function wakeHeld(Instance $default, InstanceRuntime $runtime, ?string $wanted): bool
    {
        $lastWake = Operation::query()
            ->where('kind', InstanceWake::Kind)
            ->where('target_type', OperationKinds::InstanceTarget)
            ->where('target_id', $default->id)
            ->where('triggered_by', self::Trigger)
            ->orderByDesc('id')
            ->first();
        if ($lastWake === null || ! $lastWake->status->terminal() || $lastWake->status === OperationStatus::Succeeded) {
            return false;
        }
        $recovered = Operation::query()
            ->where('target_type', OperationKinds::InstanceTarget)
            ->where('target_id', $default->id)
            ->where('id', '>', $lastWake->id)
            ->where('status', OperationStatus::Succeeded)
            ->whereIn('kind', self::WakeRecoveryKinds)
            ->exists();
        if ($recovered) {
            return false;
        }
        // A failed wake from before `seed_agent_wake_digest` existed holds immediately for the current render, and a later
        // Documents change still produces a different digest and lifts the hold.
        if ($runtime->seed_agent_wake_digest === null) {
            InstanceRuntime::query()->whereKey($runtime->id)->update(['seed_agent_wake_digest' => $wanted]);

            return true;
        }

        return $runtime->seed_agent_wake_digest === $wanted;
    }

    /**
     * One pass for every Project with a container default: an extension switch can add or withdraw an instruction source, and the
     * scheduler's sweep finds seeds taken before or without the folder.
     */
    public static function dispatchAll(): void
    {
        foreach (Instance::query()->where('name', DefaultInstanceName::Name)->whereHas('runtime')->pluck('project_id') as $projectId) {
            self::dispatch(ValidatedData::integer($projectId));
        }
    }

    /** The refresh's `triggered_by`. */
    public const string Trigger = 'agent-instructions';

    /**
     * The digest of the agent folder and the links into it, in the form the seed placement reads from disk into the manifest
     * (instance_seed_files.py `agent_digest`): the folder's path, each file's content digest, and each link's target. Null without a
     * folder.
     *
     * @param  mixed  $seedFiles  Seed items (InstanceContainer::seedFiles or items())
     */
    public static function digest($seedFiles): ?string
    {
        $folder = null;
        $files = [];
        $links = [];
        foreach (is_array($seedFiles) ? $seedFiles : [] as $item) {
            if (is_array($item) && is_array($item['folder'] ?? null) && is_string($item['folder']['path'] ?? null)) {
                $folder = $item['folder']['path'];
                foreach (is_array($item['folder']['files'] ?? null) ? $item['folder']['files'] : [] as $file) {
                    if (is_array($file) && is_string($file['path'] ?? null) && is_string($file['content'] ?? null)) {
                        $files[$file['path']] = hash('sha256', $file['content']);
                    }
                }
            }
        }
        if ($folder === null) {
            return null;
        }
        foreach (is_array($seedFiles) ? $seedFiles : [] as $item) {
            $link = is_array($item) && is_array($item['link'] ?? null) ? $item['link'] : null;
            if (is_string($link['path'] ?? null) && is_string($link['target'] ?? null) && str_starts_with($link['target'], $folder.'/')) {
                $links[$link['path']] = $link['target'];
            }
        }
        ksort($files, SORT_STRING);
        ksort($links, SORT_STRING);

        return hash('sha256', json_encode(['files' => (object) $files, 'folder' => $folder, 'links' => (object) $links], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }

    /**
     * The digest of the Project's agent instructions as they render now, which a clone's seed must hold. Null when they break a limit:
     * the last good seed serves. A store that does not answer fails the read. Runs outside a database transaction.
     */
    public static function wanted(Project $project): ?string
    {
        $instructions = app(InstanceAgentInstructions::class);
        try {
            return self::digest(self::items($instructions->intent($project, $instructions->read($project))));
        } catch (ResourceOperationException $refused) {
            if (in_array($refused->errorCode, ['projects.agent_instructions_too_large', 'projects.agent_instructions_invalid'], true)) {
                return null;
            }
            throw $refused;
        }
    }

    /**
     * Records the agent digest of the seed a run promoted, from the run's result: the play reads it from the promoted snapshot's own
     * manifest (`seed_agent_digest`, `seed_promoted`). A run that promoted no seed records nothing, and an older run that finishes
     * after a newer seed was taken never overwrites it.
     *
     * @param  array<array-key, mixed>  $result
     */
    public static function recordSeed(Operation $operation, array $result, bool $takenAt = false): void
    {
        if (($result['seed_promoted'] ?? null) !== true) {
            return;
        }
        $digest = is_string($result['seed_agent_digest'] ?? null) ? $result['seed_agent_digest'] : null;
        InstanceRuntime::query()->where('instance_id', $operation->target_id)
            ->where(static fn ($query) => $query->whereNull('seed_taken_at')->orWhere('seed_taken_at', '<=', $operation->started_at ?? $operation->created_at))
            ->update(['seed_agent_digest' => $digest, 'seed_agent_wake_digest' => null, ...($takenAt ? ['seed_taken_at' => now()] : [])]);
    }

    /**
     * The seed items of a rendered folder (InstanceAgentInstructions::intent) with the four links, as InstanceContainer::seedFiles
     * places them.
     *
     * @param  array{folder: string, files: list<array{path: string, content: string}>}  $intent
     * @return list<array<string, mixed>>
     */
    public static function items(array $intent): array
    {
        return [['folder' => ['path' => $intent['folder'], 'files' => $intent['files']]],
            ...array_map(static fn (array $link): array => ['link' => $link], InstanceAgentInstructions::links())];
    }
}
