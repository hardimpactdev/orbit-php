<?php

declare(strict_types=1);

use App\Actions\Instances\StartDevelopmentInstanceCreateAction;
use App\Data\Instances\CreateInstanceData;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\Deployment\ContainerDeployOutcome;
use App\Domain\Instances\Deployment\InstanceDeployProjection;
use App\Domain\Instances\DevelopmentInstanceCreateAdmission;
use App\Domain\Instances\DevelopmentInstanceCreateProjection;
use App\Domain\Instances\InstanceAgentInstructions;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\PhpSymbolIndexRefresh;
use App\Domain\Instances\Power\InstanceSleep;
use App\Domain\Instances\Power\InstanceWake;
use App\Domain\Operations\OperationStatus;
use App\Domain\Proof\ProofSeeds;
use App\Domain\Shared\ResourceOperationException;
use App\Jobs\Instances\RefreshDefaultAgentInstructions;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use Illuminate\Contracts\Queue\Job as QueueJob;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\Documents\Actions\DocumentTreeAction;
use Orbit\Extensions\Documents\Models\ProjectDocumentEntry;
use Orbit\Extensions\Documents\Models\ProjectDocumentUpload;
use Orbit\Extensions\Documents\Models\ProjectDocumentVersion;
use Tests\Support\SeededAgentDigest;

require_once __DIR__.'/AgentInstructionsHelpers.php';

// A change to a Project's agent instructions retakes its container default's seed, which every new copy inherits, through the seed
// refresh alone: no deployment touches the default's tree (docs/reference/development-containers.md#agent-instructions).
uses(RefreshDatabase::class);

beforeEach(fn () => instructionsDatabase($this));

afterEach(fn () => instructionsDatabaseClosed($this));

/** One pass of the job, synchronously. */
function refreshPass(Instance $default): void
{
    app(RefreshDefaultAgentInstructions::class, ['projectId' => $default->project_id])->handle(app(InstanceAgentInstructions::class), app(PhpSymbolIndexRefresh::class));
}

/** One pass of the job with a queue job at hand: the seconds it released itself for, or null when it did not. */
function releasedPass(Instance $default): ?int
{
    $released = null;
    $job = Mockery::mock(QueueJob::class);
    $job->shouldReceive('release')->andReturnUsing(static function (int $delay) use (&$released): void {
        $released = $delay;
    });
    $pass = app(RefreshDefaultAgentInstructions::class, ['projectId' => $default->project_id]);
    $pass->setJob($job);
    $pass->handle(app(InstanceAgentInstructions::class), app(PhpSymbolIndexRefresh::class));

    return $released;
}

/** The seed refresh failed, now, with the code. */
function refreshFailed(Operation $refresh, string $code = 'instance.php_index_failed'): void
{
    $refresh->forceFill(['status' => OperationStatus::Failed, 'error_code' => $code, 'finished_at' => now(), 'lock_key' => null])->save();
}

/** How many seed refreshes the default has had. */
function refreshCount(Instance $default): int
{
    return Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->where('target_id', $default->id)->count();
}

/** The AGENTS.md a seed refresh places in the seed. */
function refreshedAgents(Operation $refresh): string
{
    return collect($refresh->input['container']['seed_files'])->firstWhere('folder.path', InstanceAgentInstructions::Folder)['folder']['files'][0]['content'];
}

/** The seed refresh succeeded: its projection records the seed it took. */
function refreshSettled(Operation $refresh): void
{
    $refresh->forceFill(['status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'seed-run']])->save();
    app(PhpSymbolIndexRefresh::class)->apply($refresh, ['run_id' => 'seed-run', 'status' => 'succeeded', 'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        // The play's word on the seed it promoted, read from that snapshot's manifest: here, what the run placed.
        'result' => ['seed_promoted' => true, 'seed_agent_digest' => RefreshDefaultAgentInstructions::digest($refresh->input['container']['seed_files'])]]);
    $refresh->refresh()->forceFill(['lock_key' => null])->save();
}

/** A new version of the Document at `$name`. */
function reviseDocument(object $test, int $projectId, string $name, string $body, int $number): void
{
    $entry = ProjectDocumentEntry::query()->where('project_id', $projectId)->where('name', $name)->sole();
    $key = "documents/{$entry->id}/{$number}";
    $upload = ProjectDocumentUpload::query()->create(['project_id' => $projectId, 'entry_id' => $entry->id, 'storage_key' => $key, 'state' => 'published']);
    $version = ProjectDocumentVersion::query()->create(['entry_id' => $entry->id, 'upload_id' => $upload->id, 'number' => $number, 'media_type' => 'text/markdown',
        'size_bytes' => strlen($body), 'sha256' => hash('sha256', $body), 'storage_key' => $key]);
    $test->bodies[$key] = $body;
    $entry->update(['current_version_id' => $version->id, 'revision' => $number]);
}

it('queues the refresh for a Document change, a bulk removal of the agent folder, and an extension switch', function (): void {
    $default = instructedDefault();
    $pushed = static fn (): int => Queue::pushed(RefreshDefaultAgentInstructions::class, static fn (RefreshDefaultAgentInstructions $job): bool => $job->projectId === $default->project_id)->count();
    Queue::fake();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "Run the tests.\n");
    expect($pushed())->toBeGreaterThan(0);

    Queue::fake();
    $folder = ProjectDocumentEntry::query()->where('project_id', $default->project_id)->where('name', 'agent')->sole();
    app(DocumentTreeAction::class)->remove($default->project_id, $folder->id, $folder->revision, recursive: true);
    expect($pushed())->toBe(1);

    Queue::fake();
    app(ExtensionStore::class)->set('documents', false);
    expect($pushed())->toBe(1);
});

it('retakes the seed through the seed refresh, never a deployment, until the seed holds the current text', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");

    refreshPass($default);
    $first = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole();
    expect(Operation::query()->where('kind', 'instance.deploy')->exists())->toBeFalse()
        ->and($first->triggered_by)->toBe(RefreshDefaultAgentInstructions::Trigger)
        ->and($first->input['seed_refresh'])->toBeTrue()
        ->and($first->input['seed_commit'])->toBe(str_repeat('c', 40))
        ->and(refreshedAgents($first))->toEndWith(InstanceAgentInstructions::ProjectHeading."\n\nFirst.\n");

    // While the refresh runs, a pass starts nothing and checks again later.
    refreshPass($default);
    expect(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->count())->toBe(1);

    // The refresh failed: the last good seed stays, and the next pass tries again after its wait.
    refreshFailed($first);
    $this->travel(RefreshDefaultAgentInstructions::RecheckSeconds + 1)->seconds();
    refreshPass($default);
    $second = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail();
    expect($second->id)->not->toBe($first->id);

    // It succeeded: the seed records what it holds, and a pass with the same text starts nothing.
    refreshSettled($second);
    expect($second->refresh()->status)->toBe(OperationStatus::Succeeded);
    expect(InstanceRuntime::query()->where('instance_id', $default->id)->value('seed_agent_digest'))->not->toBeNull();
    refreshPass($default);
    expect(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->count())->toBe(2);

    // An edit back and forth converges on the latest text.
    reviseDocument($this, $default->project_id, 'AGENTS.md', "Second.\n", 2);
    refreshPass($default);
    $third = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail();
    expect(refreshedAgents($third))->toEndWith("\n\nSecond.\n");
});

it('keeps the seed and tries again when the Documents store does not answer', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    $this->bodies = [];

    refreshPass($default);

    expect(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->exists())->toBeFalse();
});

it('waits for a default without a seed', function (): void {
    $default = instructedDefault();
    $default->runtime()->get()->each->update(['seed_commit' => null]);
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");

    refreshPass($default);

    expect(Operation::query()->whereIn('kind', [PhpSymbolIndexRefresh::Kind, 'instance.deploy'])->exists())->toBeFalse();
});

it('digests the agent folder and the four links, and nothing for a seed without the folder', function (): void {
    $items = RefreshDefaultAgentInstructions::items(['folder' => InstanceAgentInstructions::Folder, 'files' => [['path' => 'AGENTS.md', 'content' => "x\n"]]]);
    $owned = array_map(static fn (array $item): array => isset($item['link']) ? ['link' => [...$item['link'], 'owner' => ['uid' => 2750, 'gid' => 2750]]] : $item, $items);

    expect(RefreshDefaultAgentInstructions::digest($items))->toBe(RefreshDefaultAgentInstructions::digest(array_reverse($owned)))
        ->and(RefreshDefaultAgentInstructions::digest(array_slice($items, 1)))->toBeNull();
});

it('digests the render in the form the seed placement reads from disk, so the gate compares like with like', function (): void {
    $items = [['folder' => ['path' => '/f', 'files' => [['path' => 'AGENTS.md', 'content' => "x\n"], ['path' => '.skills/a/SKILL.md', 'content' => "s\n"]]]],
        ['link' => ['path' => '/l', 'target' => '/f/AGENTS.md', 'owner' => ['uid' => 1, 'gid' => 1]]], ['link' => ['path' => '/other', 'target' => '/etc/x']]];
    // instance_seed_files.py `agent_digest`: json.dumps(sort_keys=True, separators=(",", ":")) of the same three keys.
    $canonical = '{"files":{".skills/a/SKILL.md":"'.hash('sha256', "s\n").'","AGENTS.md":"'.hash('sha256', "x\n").'"},"folder":"/f","links":{"/l":"/f/AGENTS.md"}}';

    expect(RefreshDefaultAgentInstructions::digest($items))->toBe(hash('sha256', $canonical));
});

it('records a promoted seed\'s digest from the run\'s result, and never lets an older run overwrite a newer seed', function (): void {
    $default = instructedDefault();
    $runtime = $default->runtime()->firstOrFail();
    $older = Operation::query()->create(['kind' => PhpSymbolIndexRefresh::Kind, 'target_type' => 'instance', 'target_id' => $default->id, 'status' => 'running',
        'node_id' => $default->node_id, 'input' => [], 'started_at' => now()->subMinutes(10)]);
    $runtime->forceFill(['seed_taken_at' => now()->subMinute(), 'seed_agent_digest' => 'newer'])->saveQuietly();

    RefreshDefaultAgentInstructions::recordSeed($older, ['seed_promoted' => true, 'seed_agent_digest' => 'older']);
    expect($runtime->refresh()->seed_agent_digest)->toBe('newer');

    $newer = Operation::query()->create(['kind' => PhpSymbolIndexRefresh::Kind, 'target_type' => 'instance', 'target_id' => $default->id, 'status' => 'running',
        'node_id' => $default->node_id, 'input' => [], 'started_at' => now()]);
    RefreshDefaultAgentInstructions::recordSeed($newer, ['seed_agent_digest' => 'not promoted']);
    expect($runtime->refresh()->seed_agent_digest)->toBe('newer');
    RefreshDefaultAgentInstructions::recordSeed($newer, ['seed_promoted' => true, 'seed_agent_digest' => 'promoted'], takenAt: true);
    expect($runtime->refresh()->seed_agent_digest)->toBe('promoted');
});

it('never builds the PHP index in an instruction refresh', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");

    refreshPass($default);

    expect(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole()->input['container'])->not->toHaveKey('php_index');
});

it('wakes a sleeping default through the wake path before it refreshes the seed', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Stopped])->saveQuietly();
    Operation::query()->create(['kind' => InstanceSleep::Kind, 'target_type' => 'instance', 'target_id' => $default->id, 'status' => 'succeeded',
        'node_id' => $default->node_id, 'input' => []]);

    refreshPass($default);

    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->sole()->triggered_by)->toBe(RefreshDefaultAgentInstructions::Trigger)
        ->and(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->exists())->toBeFalse();
});

it('refreshes a nested-fleet default\'s seed too, under the seed hold that its proof seed needs', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    // A runtime keeps its project, so the nested default's record is its own (PhpSymbolIndexTest).
    $runtime = $default->runtime()->firstOrFail();
    $runtime->delete();
    InstanceRuntime::query()->create(['instance_id' => $default->id, 'node_id' => $default->node_id, 'incus_project' => InstancePlacement::NestedProject,
        'container_name' => $runtime->container_name, 'bridge_address' => $runtime->bridge_address, 'runtime_version' => $runtime->runtime_version,
        'agent_version' => $runtime->agent_version, 'power_state' => InstanceRuntimePowerState::Running, 'seed_commit' => str_repeat('c', 40),
        'idmap_size' => 101000000, 'seed_agent_digest' => 'an older seed']);

    refreshPass($default);

    $refresh = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole();
    expect($refresh->input['seed_refresh'])->toBeTrue()
        // The seed-hold machinery counts the refresh as a seed writer, as a deployment.
        ->and(ProofSeeds::SeedWriters)->toContain(PhpSymbolIndexRefresh::Kind);
    // An index run on that default stays refused: only the deployment and the instruction refresh take its seed.
    expect(fn () => app(PhpSymbolIndexRefresh::class)->start($default->refresh(), null, null))->toThrow(ResourceOperationException::class);
});

it('checks the source default digest on a failed create retry before cloning', function (): void {
    $default = instructedDefault();
    $default->runtime()->firstOrFail()->forceFill(['seed_agent_digest' => 'old-digest'])->saveQuietly();
    $reserved = Instance::query()->create([
        'project_id' => $default->project_id, 'node_id' => $default->node_id, 'name' => 'retry-copy',
        'source_layout' => $default->source_layout, 'checkout_path' => '/srv/workspace',
        'status' => InstanceState::Reserved, 'first_setup_pending' => true,
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $reserved->id, 'node_id' => $default->node_id, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$reserved->id, 'bridge_address' => '10.253.0.99',
        'runtime_version' => '1', 'agent_version' => '1', 'power_state' => InstanceRuntimePowerState::Stopped,
        'clone_source_instance_id' => $default->id, 'idmap_size' => 101000000,
    ]);
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "Changed.\n");
    Queue::fake();

    $data = new CreateInstanceData(projectId: $default->project_id, nodeId: $default->node_id, name: 'retry-copy', root: null, domain: null, branch: null);
    expect(fn () => app(StartDevelopmentInstanceCreateAction::class)->execute($data, 'operator', null))
        ->toThrow(ResourceOperationException::class, 'bringing its seed to the current agent instructions');
});

it('allows a verified last-good seed when wanted is null, but refuses an unknown digest', function (): void {
    $default = instructedDefault();
    $admission = app(DevelopmentInstanceCreateAdmission::class);

    $default->runtime()->firstOrFail()->forceFill(['seed_agent_digest' => 'verified-digest'])->saveQuietly();
    $admission->assertAgentSeed($default->refresh(), null);
    expect(true)->toBeTrue();

    $default->runtime()->firstOrFail()->forceFill(['seed_agent_digest' => null])->saveQuietly();
    Queue::fake();
    expect(fn () => $admission->assertAgentSeed($default->refresh(), null))
        ->toThrow(ResourceOperationException::class, 'bringing its seed to the current agent instructions');
    expect(Queue::pushed(RefreshDefaultAgentInstructions::class))->toHaveCount(0);
});

it('records a promoted seed digest from a successful container deployment', function (): void {
    SeededAgentDigest::$enabled = false;
    try {
        $default = instructedDefault();
        $runtime = $default->runtime()->firstOrFail();
        $runtime->forceFill(['seed_taken_at' => now()->subMinutes(10), 'seed_agent_digest' => 'digest-a'])->saveQuietly();
        $history = InstanceDeployment::query()->create([
            'instance_id' => $default->id, 'project_id' => $default->project_id, 'node_id' => $default->node_id,
            'branch' => 'main', 'status' => 'running', 'started_at' => now()->subMinute(),
        ]);
        $operation = Operation::query()->create([
            'kind' => 'instance.deploy', 'target_type' => 'instance', 'target_id' => $default->id,
            'node_id' => $default->node_id, 'status' => OperationStatus::Running,
            'started_at' => now()->subMinute(),
            'state' => ['swamp_run_id' => 'deploy-run'],
            'input' => ['deployment' => ['variant' => 'container', 'home' => '/srv/workspace', 'container' => ['processes' => []], 'history_id' => $history->id]],
        ]);
        app(InstanceDeployProjection::class)->apply($operation, [
            'run_id' => 'deploy-run', 'status' => 'succeeded',
            'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'result' => ['steps' => [ContainerDeployOutcome::ResultStep => ['stdout' => json_encode([
                'commit' => str_repeat('d', 40), 'seed_promoted' => true, 'seed_agent_digest' => 'digest-b',
            ], JSON_THROW_ON_ERROR)]]],
        ]);

        expect($runtime->refresh()->seed_agent_digest)->toBe('digest-b')
            ->and($runtime->seed_taken_at)->not->toBeNull();
    } finally {
        SeededAgentDigest::$enabled = true;
    }
});

it('records a promoted seed digest even when a refresh or deployment fails after promotion', function (): void {
    $default = instructedDefault();
    $runtime = $default->runtime()->firstOrFail();
    $runtime->forceFill(['seed_taken_at' => now()->subMinutes(10), 'seed_agent_digest' => 'digest-a'])->saveQuietly();

    $refresh = Operation::query()->create([
        'kind' => PhpSymbolIndexRefresh::Kind, 'target_type' => 'instance', 'target_id' => $default->id,
        'node_id' => $default->node_id, 'status' => OperationStatus::Running,
        'started_at' => now()->subMinute(), 'state' => ['swamp_run_id' => 'fail-refresh'], 'input' => [],
    ]);
    app(PhpSymbolIndexRefresh::class)->apply($refresh, [
        'run_id' => 'fail-refresh', 'status' => 'failed',
        'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['seed_promoted' => true, 'seed_agent_digest' => 'digest-b'],
    ]);
    expect($runtime->refresh()->seed_agent_digest)->toBe('digest-b');

    [, $failedDeployPayload] = ContainerDeployOutcome::from([
        'status' => 'failed',
        'result' => [
            'summary' => ['failed_steps' => ['Seed the container']],
            'steps' => [ContainerDeployOutcome::ResultStep => ['stdout' => json_encode([
                'seed_promoted' => true, 'seed_agent_digest' => 'digest-c',
            ], JSON_THROW_ON_ERROR)]],
        ],
    ]);
    expect($failedDeployPayload['seed_promoted'])->toBeTrue()
        ->and($failedDeployPayload['seed_agent_digest'])->toBe('digest-c');
});

it('clears seed_agent_digest on a failed container deployment after seed promotion so old seed_commit is not paired with new digest', function (): void {
    $default = instructedDefault();
    $runtime = $default->runtime()->firstOrFail();
    $oldCommit = $runtime->seed_commit;
    $runtime->forceFill(['seed_taken_at' => now()->subMinutes(10), 'seed_agent_digest' => 'digest-a'])->saveQuietly();
    $history = InstanceDeployment::query()->create([
        'instance_id' => $default->id, 'project_id' => $default->project_id, 'node_id' => $default->node_id,
        'branch' => 'main', 'status' => 'running', 'started_at' => now()->subMinute(),
    ]);
    $operation = Operation::query()->create([
        'kind' => 'instance.deploy', 'target_type' => 'instance', 'target_id' => $default->id,
        'node_id' => $default->node_id, 'status' => OperationStatus::Running,
        'started_at' => now()->subMinute(),
        'state' => ['swamp_run_id' => 'fail-deploy-run'],
        'input' => ['deployment' => ['variant' => 'container', 'home' => '/srv/workspace', 'container' => ['processes' => []], 'history_id' => $history->id]],
    ]);

    app(InstanceDeployProjection::class)->apply($operation, [
        'run_id' => 'fail-deploy-run', 'status' => 'failed',
        'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => [
            'summary' => ['failed_steps' => ['Seed the container']],
            'steps' => [ContainerDeployOutcome::ResultStep => ['stdout' => json_encode([
                'seed_promoted' => true, 'seed_agent_digest' => 'digest-b',
            ], JSON_THROW_ON_ERROR)]],
        ],
    ]);

    expect($runtime->refresh()->seed_commit)->toBe($oldCommit)
        ->and($runtime->seed_agent_digest)->toBeNull();
});

it('records the promoted seed digest on a first container default create', function (): void {
    SeededAgentDigest::$enabled = false;
    try {
        $default = instructedDefault();
        $runtime = $default->runtime()->firstOrFail();
        $runtime->forceFill(['seed_commit' => null, 'seed_taken_at' => null, 'seed_agent_digest' => null])->saveQuietly();
        $default->forceFill(['status' => InstanceState::Reserved, 'first_setup_pending' => true])->saveQuietly();
        $operation = Operation::query()->create([
            'kind' => 'instance.create', 'target_type' => 'instance', 'target_id' => $default->id,
            'node_id' => $default->node_id, 'status' => OperationStatus::Running,
            'started_at' => now()->subMinute(),
            'state' => ['swamp_run_id' => 'create-run'],
            'input' => ['instance_id' => $default->id, 'members' => [], 'direct_provisioning' => ['resolve' => ['branch' => 'main'], 'container' => ['processes' => []]]],
        ]);
        Queue::fake();

        app(DevelopmentInstanceCreateProjection::class)->apply($operation, [
            'run_id' => 'create-run', 'status' => 'succeeded',
            'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'result' => [
                'ready' => true,
                'instance_id' => $default->id,
                'commit' => str_repeat('e', 40),
                'seed_promoted' => true,
                'seed_agent_digest' => 'first-create-digest',
            ],
        ]);

        expect($runtime->refresh()->seed_agent_digest)->toBe('first-create-digest')
            ->and($runtime->seed_commit)->toBe(str_repeat('e', 40))
            ->and($runtime->seed_taken_at)->not->toBeNull();
    } finally {
        SeededAgentDigest::$enabled = true;
    }
});

it('waits a minute after a failed refresh and doubles the wait with each failure, up to an hour', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    $this->travelTo(now()->startOfSecond());
    $waits = [60, 120, 240, 480, 960, 1920, 3600, 3600];

    foreach ($waits as $failures => $wait) {
        refreshPass($default);
        $refresh = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail();
        expect(refreshCount($default))->toBe($failures + 1);
        refreshFailed($refresh);

        // Until the wait ends, a pass releases itself for what is left of it and starts nothing.
        $this->travel($wait - 10)->seconds();
        expect(releasedPass($default))->toBe(10)
            ->and(refreshCount($default))->toBe($failures + 1);
        $this->travel(10)->seconds();
    }
    refreshPass($default);
    expect(refreshCount($default))->toBe(count($waits) + 1);
});

it('lets every dispatched pass share one backoff, so many dispatches start one refresh per wait', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    refreshPass($default);
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole());

    // A refused clone dispatches a pass each time: a dozen of them start nothing inside the wait.
    foreach (range(1, 12) as $dispatch) {
        refreshPass($default);
    }
    expect(refreshCount($default))->toBe(1);

    // After it, a dozen start one refresh: the second pass finds it running.
    $this->travel(RefreshDefaultAgentInstructions::RecheckSeconds + 1)->seconds();
    foreach (range(1, 12) as $dispatch) {
        refreshPass($default);
    }
    expect(refreshCount($default))->toBe(2);

    // And when that one fails too, a dozen more start nothing for the longer wait.
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail());
    $this->travel(RefreshDefaultAgentInstructions::RecheckSeconds + 1)->seconds();
    foreach (range(1, 12) as $dispatch) {
        refreshPass($default);
    }
    expect(refreshCount($default))->toBe(2);
});

it('stops when the default moved past its seed, however long it waits, and resumes once a seed is taken', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    refreshPass($default);
    // The default's last deployment failed after its checkout: its HEAD is another commit than its seed's.
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole(), RefreshDefaultAgentInstructions::SeedMoved);

    // The pass ends without releasing itself, and no later pass, an hour or a day on, starts another run.
    Queue::fake();
    expect(releasedPass($default))->toBeNull()
        ->and(refreshCount($default))->toBe(1);
    foreach ([RefreshDefaultAgentInstructions::MaxBackoffSeconds, 24 * 3600] as $later) {
        $this->travel($later)->seconds();
        expect(releasedPass($default))->toBeNull()
            ->and(refreshCount($default))->toBe(1);
    }
    expect(Queue::pushed(RefreshDefaultAgentInstructions::class)->count())->toBe(0);

    // The next passed deployment takes a seed. The instructions may differ from its digest, and then the refresh runs again.
    $default->runtime()->firstOrFail()->forceFill(['seed_taken_at' => now(), 'seed_agent_digest' => 'a seed of an older text'])->saveQuietly();
    refreshPass($default);
    expect(refreshCount($default))->toBe(2);
});

it('counts only the failures since the seed was taken, and a run that is not a failure ends them', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    $this->travelTo(now()->startOfSecond());
    refreshPass($default);
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole());
    $this->travel(61)->seconds();
    refreshPass($default);
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail());

    // Two failures: the wait is two minutes.
    $this->travel(100)->seconds();
    expect(releasedPass($default))->toBe(20);

    // A seed taken since, by a deployment, starts the count again: the wait is a minute from the next failure.
    $default->runtime()->firstOrFail()->forceFill(['seed_taken_at' => now(), 'seed_agent_digest' => 'a seed of an older text'])->saveQuietly();
    $this->travel(1)->seconds();
    refreshPass($default);
    expect(refreshCount($default))->toBe(3);
    refreshFailed(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->orderByDesc('id')->firstOrFail());
    $this->travel(50)->seconds();
    expect(releasedPass($default))->toBe(10);
});
