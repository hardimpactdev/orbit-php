<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubCheckRun;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Projects\ProjectRustSettlement;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Foundation\Testing\DatabaseTruncation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Queue;
use Tests\Support\ProjectWorkerProof;
use Tests\Support\SwampNodeFixture;

if (getenv('PROJECT_PROOF_WORKER_SOCKET') === false) {
    uses(LazilyRefreshDatabase::class);
} else {
    uses(DatabaseTruncation::class);
    ProjectWorkerProof::useMigratedDatabase();
}

it('pins the authenticated native result before waking the Project worker', function (string $kind, bool $timeout = false, bool $refused = false, bool $cleanup = true): void {
    Queue::fake();
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $project = new Project([
        'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true,
        'review_and_merge' => true, 'merge_check' => 'Required checks',
    ]);
    $project->forceFill(['id' => 32])->save();
    $head = str_repeat('b', 40);
    $sha = str_repeat('c', 40);
    if ($kind === 'project.pr_merge') {
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization', 'https://github.com/apps/gate', 'unused'));
        $github = Mockery::mock(GitHubApi::class);
        $github->shouldReceive('repositoryInstallation')->andReturn(7);
        $github->shouldReceive('repositoryReviewsToken')->andReturn('fixture-pr-read');
        $github->shouldReceive('repositoryChecksToken')->andReturn('fixture-check-read');
        $open = new GitHubPullRequest(GitHubPullRequestState::Open, true, 'clean', $head, 'main', headRef: 'topic');
        $merged = new GitHubPullRequest(GitHubPullRequestState::Merged, null, null, $head, 'main', mergeCommitSha: $sha, headRef: 'topic');
        $reads = $timeout && $cleanup ? [$open, $refused ? $open : $merged] : [$open];
        if (getenv('PROJECT_PROOF_WORKER_SOCKET') !== false) {
            $reads = [...$reads, ...$reads];
        }
        $github->shouldReceive('pullRequest')->times(count($reads))->andReturn(...$reads);
        $github->shouldReceive('checkRuns')->andReturn([
            new GitHubCheckRun('Required checks', 'success', null, status: 'completed', headSha: $head, appSlug: 'github-actions'),
        ]);
        app()->instance(GitHubApi::class, $github);
    }
    $capture = ['pr_receipt' => json_encode(['merged' => true, 'sha' => $sha], JSON_THROW_ON_ERROR)];
    $admit = function (bool $worker) use ($project, $head): Operation {
        $url = '/api/v1/projects/'.$project->id;
        $response = $this->postJson($url.'/pr-merge', ['pull_request' => 42, 'head_sha' => $head], ['Idempotency-Key' => $worker ? 'merge-worker' : 'merge-stock']);

        return Operation::query()->findOrFail($response->assertAccepted()->json('data.id'));
    };
    if ($timeout) {
        $capture = ['steps' => [
            'Enqueue or squash on expected head' => ['status' => 'failed', 'exit_code' => 124],
            'Clean up the token' => ['status' => $cleanup ? 'succeeded' : 'failed'],
        ]];
    }
    $settle = static function (Operation $operation) use ($capture, $timeout, $refused): Operation {
        $operation->update(['state' => [...$operation->state, 'swamp_run_id' => 'fixture-'.$operation->id]]);
        $result = ['run_id' => 'fixture-'.$operation->id, 'status' => $timeout || $refused ? 'failed' : 'succeeded', 'result' => $capture,
            'error_code' => $timeout || $refused ? 'operation.native_failed' : null,
            'failure' => ['failed_step' => 'Enqueue or squash on expected head', 'detail' => 'tasks_pr.merge_refused'],
            'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        ];

        return app(DirectOperation::class)->projection($operation)->apply($operation, $result);
    };

    $stock = $settle($admit(false));
    expect($stock->status->value)->toBe($refused ? 'failed' : 'succeeded');
    if ($timeout && ! $refused) {
        expect($stock->error_code)->toBeNull()->and($stock->result)->toBe([
            'pull_request_number' => 42, 'head_sha' => $head, 'merged' => true, 'merge_sha' => $sha,
        ]);
    }

    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    config(['orbit.rust_engine_socket' => $socket ?: '/fixture/worker.sock', 'orbit.engine.kinds' => [$kind]]);
    config(['orbit.rust_families' => 'project', 'orbit.rust_socket' => ProjectWorkerProof::publicSocket()]);
    if ($socket === false) {
        expect(fn () => ProjectRustSettlement::enabled($kind))
            ->toThrow(ResourceOperationException::class, 'The Gateway could not reach the handler for this family.');

        return;
    }
    $proof = ProjectWorkerProof::connect($socket, $kind);
    $operation = $admit(true);
    expect($operation->state[ProjectRustSettlement::Provider])->toBeTrue();
    $operation = $settle($operation);
    if ($refused) {
        expect($operation->fresh()->status->value)->toBe('failed')
            ->and($operation->fresh()->result)->toEqual($stock->fresh()->result)
            ->and($operation->fresh()->lock_key)->toBeNull()
            ->and($operation->fresh()->state)->not->toHaveKey('engine');
        $proof->assertNoStart();

        return;
    }
    $key = str_replace('.', '_', $kind);
    expect($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine'][$key]['operation_id'])->toBe($operation->id)
        ->and($operation->state['project_native_run_id'])->toBe('fixture-'.$operation->id)
        ->and($operation->lock_key)->toBe($kind === 'project.pr_merge' ? 'project:32' : null);

    // The operation must drain after the family switch has rolled back to PHP.
    config(['orbit.rust_families' => '']);
    $proof->deliverStart($operation);
    $this->getJson('/api/v1/operations/'.$operation->id)->assertOk()->assertJsonPath('data.status', 'succeeded');
    expect($operation->refresh()->status->value)->toBe('succeeded')
        ->and($operation->error_code)->toBeNull()
        ->and($operation->result)->toEqual($stock->result)
        ->and($operation->lock_key)->toBeNull();
    $sequence = $operation->sequence;
    $proof->deliverStart($operation);
    expect($operation->refresh()->sequence)->toBe($sequence);
    expect($admit(true)->id)->toBe($operation->id);
    expect(Operation::query()->where('kind', $kind)->count())->toBe(2);
})->with([
    'PR merge refusal' => ['project.pr_merge', false, true],
    'PR merge receipt' => ['project.pr_merge'],
    'PR merge with confirmed timeout readback' => ['project.pr_merge', true],
    'PR merge with unconfirmed timeout readback' => ['project.pr_merge', true, true],
    'PR merge with a timeout and failed token cleanup' => ['project.pr_merge', true, true, false],
]);
