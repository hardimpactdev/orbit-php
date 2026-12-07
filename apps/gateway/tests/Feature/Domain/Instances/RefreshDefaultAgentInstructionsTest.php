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

/** One pass of the job, synchronously, with fake queue interactions so tests can assert release(). */
function refreshPass(Instance $default): RefreshDefaultAgentInstructions
{
    $job = new RefreshDefaultAgentInstructions($default->project_id)->withFakeQueueInteractions();
    $job->handle(app(InstanceAgentInstructions::class), app(PhpSymbolIndexRefresh::class));

    return $job;
}

/** Puts the default to sleep behind a succeeded `instance.sleep` Operation. */
function sleepDefault(Instance $default): void
{
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Stopped])->saveQuietly();
    Operation::query()->create(['kind' => InstanceSleep::Kind, 'target_type' => 'instance', 'target_id' => $default->id, 'status' => 'succeeded',
        'node_id' => $default->node_id, 'input' => [], 'finished_at' => now()]);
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

    // The refresh failed: the last good seed stays, and the next pass tries again.
    $first->forceFill(['status' => OperationStatus::Failed, 'lock_key' => null])->save();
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

it('wakes a healthy sleeping default once through the wake path and refreshes the seed once it runs', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    sleepDefault($default);

    $first = refreshPass($default);
    $first->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);

    $wake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->sole();
    expect($wake->triggered_by)->toBe(RefreshDefaultAgentInstructions::Trigger)
        ->and(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->exists())->toBeFalse();

    // The wake succeeds and leaves the container running: the next pass refreshes the seed without waking again.
    $wake->forceFill(['status' => OperationStatus::Succeeded, 'lock_key' => null, 'finished_at' => now()])->save();
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Running])->saveQuietly();

    $second = refreshPass($default);
    $second->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    $refresh = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole();
    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(1)
        ->and(refreshedAgents($refresh))->toEndWith(InstanceAgentInstructions::ProjectHeading."\n\nFirst.\n");

    refreshSettled($refresh);
    $third = refreshPass($default);
    $third->assertNotReleased();
    expect($default->runtime()->firstOrFail()->seed_agent_wake_digest)->toBeNull()
        ->and(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(1)
        ->and(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->count())->toBe(1);
});

it('stops waking a sleeping default after its agent-instructions wake fails with web_unready', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    sleepDefault($default);

    $first = refreshPass($default);
    $first->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    $wake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->sole();
    $wake->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'instance.web_unready', 'lock_key' => null, 'finished_at' => now()])->save();

    // Subsequent passes (recheck and scheduler sweep) start no new wake and stop re-queueing.
    refreshPass($default)->assertNotReleased();
    refreshPass($default)->assertNotReleased();

    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(1)
        ->and(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->exists())->toBeFalse();
});

it('holds immediately on a pre-existing failed agent-instructions wake with no recorded wake digest', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    sleepDefault($default);
    Operation::query()->create(['kind' => InstanceWake::Kind, 'target_type' => 'instance', 'target_id' => $default->id,
        'node_id' => $default->node_id, 'status' => OperationStatus::Failed, 'error_code' => 'instance.web_unready',
        'triggered_by' => RefreshDefaultAgentInstructions::Trigger, 'input' => [], 'finished_at' => now()]);

    refreshPass($default)->assertNotReleased();
    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(1)
        ->and($default->runtime()->firstOrFail()->seed_agent_wake_digest)->not->toBeNull();

    // A later Documents change still lifts the hold and attempts one wake.
    reviseDocument($this, $default->project_id, 'AGENTS.md', "Second.\n", 2);
    refreshPass($default)->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(2);
});

it('resumes refreshing after a failed wake once a later wake succeeds or Documents change', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    sleepDefault($default);

    refreshPass($default);
    $failedWake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->sole();
    $failedWake->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'instance.web_unready', 'lock_key' => null, 'finished_at' => now()])->save();
    refreshPass($default)->assertNotReleased();

    // A Documents change lifts the hold for one wake attempt; if it fails again, the hold resumes without looping.
    reviseDocument($this, $default->project_id, 'AGENTS.md', "Second.\n", 2);
    refreshPass($default)->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    $secondWake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->orderByDesc('id')->firstOrFail();
    expect($secondWake->id)->not->toBe($failedWake->id);
    $secondWake->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'instance.web_unready', 'lock_key' => null, 'finished_at' => now()])->save();
    refreshPass($default)->assertNotReleased();
    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(2);

    // A later successful manual wake followed by another sleep lifts the hold so the next pass can wake again.
    Operation::query()->create(['kind' => InstanceWake::Kind, 'target_type' => 'instance', 'target_id' => $default->id,
        'node_id' => $default->node_id, 'status' => OperationStatus::Succeeded, 'triggered_by' => 'node:7', 'input' => [], 'finished_at' => now()]);
    sleepDefault($default);

    refreshPass($default)->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    $thirdWake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->orderByDesc('id')->firstOrFail();
    expect($thirdWake->triggered_by)->toBe(RefreshDefaultAgentInstructions::Trigger);

    // Once that wake succeeds and the default runs, the next pass refreshes the seed with the latest Documents.
    $thirdWake->forceFill(['status' => OperationStatus::Succeeded, 'lock_key' => null, 'finished_at' => now()])->save();
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Running])->saveQuietly();
    refreshPass($default)->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);

    $refresh = Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->sole();
    expect(refreshedAgents($refresh))->toEndWith(InstanceAgentInstructions::ProjectHeading."\n\nSecond.\n");
});

it('resumes refreshing directly when a manual or visitor wake makes the default runnable', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    sleepDefault($default);

    refreshPass($default);
    $failedWake = Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->sole();
    $failedWake->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'instance.web_unready', 'lock_key' => null, 'finished_at' => now()])->save();
    refreshPass($default)->assertNotReleased();

    // A manual or visitor wake succeeds and leaves the default running.
    Operation::query()->create(['kind' => InstanceWake::Kind, 'target_type' => 'instance', 'target_id' => $default->id,
        'node_id' => $default->node_id, 'status' => OperationStatus::Succeeded, 'triggered_by' => 'node:7', 'input' => [], 'finished_at' => now()]);
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Running])->saveQuietly();

    refreshPass($default)->assertReleased(RefreshDefaultAgentInstructions::RecheckSeconds);
    expect(Operation::query()->where('kind', InstanceWake::Kind)->where('target_id', $default->id)->count())->toBe(2)
        ->and(Operation::query()->where('kind', PhpSymbolIndexRefresh::Kind)->count())->toBe(1);
});

it('stops without rechecking on a stopped non-asleep default or a non-busy wake refusal', function (): void {
    $default = instructedDefault();
    instructedDocument($this, $default->project_id, 'agent/AGENTS.md', "First.\n");
    // Stopped without a succeeded sleep: no wake and no 409 refresh recheck loop.
    $default->runtime()->firstOrFail()->forceFill(['power_state' => InstanceRuntimePowerState::Stopped])->saveQuietly();

    refreshPass($default)->assertNotReleased();
    expect(Operation::query()->whereIn('kind', [InstanceWake::Kind, PhpSymbolIndexRefresh::Kind])->exists())->toBeFalse();

    // An unfrozen nested-fleet default whose wake is refused with 409 instance.sleep_unsupported stops without releasing.
    $runtime = $default->runtime()->firstOrFail();
    $runtime->delete();
    InstanceRuntime::query()->create(['instance_id' => $default->id, 'node_id' => $default->node_id, 'incus_project' => InstancePlacement::NestedProject,
        'container_name' => $runtime->container_name, 'bridge_address' => $runtime->bridge_address, 'runtime_version' => $runtime->runtime_version,
        'agent_version' => $runtime->agent_version, 'power_state' => InstanceRuntimePowerState::Stopped, 'seed_commit' => str_repeat('c', 40),
        'idmap_size' => 101000000, 'seed_agent_digest' => 'an older seed']);
    Operation::query()->create(['kind' => InstanceSleep::Kind, 'target_type' => 'instance', 'target_id' => $default->id, 'status' => 'succeeded',
        'node_id' => $default->node_id, 'input' => [], 'result' => ['sleep' => 'stopped'], 'finished_at' => now()]);

    refreshPass($default)->assertNotReleased();
    expect(Operation::query()->whereIn('kind', [InstanceWake::Kind, PhpSymbolIndexRefresh::Kind])->exists())->toBeFalse();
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
