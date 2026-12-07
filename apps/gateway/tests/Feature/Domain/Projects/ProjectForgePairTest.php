<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Projects\ScheduledProjectMaintenance;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Activity;
use App\Models\Operation;
use App\Models\Project;
use App\Models\ProjectInspection;
use App\Models\Setting;
use App\Models\Task;
use Illuminate\Foundation\Testing\DatabaseTruncation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Illuminate\Support\Str;
use Symfony\Component\Process\Process;
use Symfony\Component\Yaml\Yaml;
use Tests\Support\HandshakeCountingServe;
use Tests\Support\ProjectWorkerProof;
use Tests\Support\SwampNodeFixture;

pest()->group('project-forge-pair');

/** @param array<string,string|false> $env */
function projectForgeCommand(string $workflow, string $step, array $env, bool $shortenWait = false): Process
{
    $definition = Yaml::parseFile(base_path('../../swamp/workflows/workflow-'.$workflow.'.yaml'));
    $matched = collect($definition['jobs'])->flatMap(fn (array $job): array => $job['steps'])->sole('name', $step);
    $script = $matched['task']['inputs']['run'];
    if ($shortenWait) {
        $script = str_replace('timeout 60 ', 'timeout 1 ', $script);
    }

    $process = Process::fromShellCommandline($script, env: $env, timeout: 10);
    $process->run();

    return $process;
}

/** @param list<array<string,mixed>> $jobs */
function projectForgeSettle(HandshakeCountingServe $serve, Operation $operation, string $run, string $status, array $jobs): void
{
    $direct = app(DirectOperation::class);
    $now = now()->toISOString();
    $history = ['id' => $run, 'workflowName' => $direct->workflowFor($operation), 'status' => $status,
        'startedAt' => $now, 'completedAt' => $now,
        'inputs' => ['operation_id' => $operation->id, 'node_id' => $operation->node_id, 'kind' => $operation->kind],
        'jobs' => $jobs];
    $serve->answer = static fn (array $frame): array => ['type' => $frame['type'], 'id' => $frame['id'], 'payload' => ['data' => match ($frame['type']) {
        'workflow.history.get' => $history,
        'workflow.run.search' => ['results' => []],
        default => throw new RuntimeException('Unexpected fixture history request.'),
    }]];
    $selector = $direct->definition($operation)['terminal_result'];
    app(SwampCommandStep::class)->projectTerminal($operation, ['id' => $run, 'status' => $status], $selector);
    $serve->answer = null;
}

if (getenv('PROJECT_PROOF_FORGE') !== false) {
    uses(DatabaseTruncation::class);
    ProjectWorkerProof::useMigratedDatabase();
} else {
    uses(LazilyRefreshDatabase::class);
}

it('compares Project squash projection across a TLS forge', function (string $mode): void {
    $fixture = getenv('PROJECT_PROOF_FORGE');
    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    if ($fixture === false || $socket === false) {
        $this->markTestSkipped('Run this proof with project/run-public-pair.');
    }

    Queue::fake();
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['app.url' => 'https://gateway.orbit']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $project = Project::query()->create([
        'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check',
        'review_and_merge' => true, 'merge_check' => 'Required checks',
    ]);
    $key = file_get_contents($fixture.'/forge.key');
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization', 'https://github.com/apps/gate', $key));
    $serve = new HandshakeCountingServe;
    app()->instance(WebSocketClient::class, $serve);
    config(['swamp.address' => '127.0.0.1', 'swamp.ca_path' => $fixture.'/ca.crt',
        'swamp.run_token' => 'fixture-run', 'swamp.read_token' => 'fixture-read']);

    $head = str_repeat('b', 40);
    $sha = str_repeat('c', 40);
    $comparison = [];
    foreach (['stock', 'rust'] as $owner) {
        $ready = $fixture.'/ready-'.$owner;
        $server = new Process(['python3', $fixture.'/forge-fixture.py', $ready,
            '--cert', $fixture.'/forge.crt', '--key', $fixture.'/forge.key', '--mode', $mode,
            '--port', (string) getenv('PROJECT_PROOF_FORGE_PORT')]);
        $server->start();
        try {
            for ($attempt = 0; $attempt < 100 && ! is_file($ready) && $server->isRunning(); $attempt++) {
                usleep(10000);
            }
            $port = (int) file_get_contents($ready);
            expect($port)->toBeGreaterThan(0);
            Http::globalOptions(['verify' => $fixture.'/ca.crt', 'proxy' => '',
                'curl' => [CURLOPT_CONNECT_TO => ['api.github.com:443:127.0.0.1:'.$port]]]);
            $proof = $owner === 'rust' ? ProjectWorkerProof::connect($socket, 'project.pr_merge') : null;
            $path = '/api/v1/projects/'.$project->id.'/pr-merge';
            $input = ['pull_request' => 42, 'head_sha' => $head];
            $headers = ['Idempotency-Key' => 'forge-'.$owner];
            $admission = $this->postJson($path, $input, $headers);
            expect($admission->status())->toBe(202, $owner.': '.(string) $admission->json('error.code'));
            $operation = Operation::query()->findOrFail($admission->json('data.id'));
            expect(Activity::query()->where('request_id', $admission->json('meta.request_id'))
                ->where('command', 'project:pr-merge')->count())->toBe(1);

            $replay = function () use ($project, $input, $headers, $operation): void {
                $before = Activity::query()->where('command', 'project:pr-merge')->count();
                $mcp = $this->postJson('https://gateway.orbit/mcp', [
                    'jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
                    'params' => [
                        'name' => 'project-pr-merge',
                        'arguments' => ['project' => $project->id, ...$input, ...$headers],
                    ],
                ])->assertOk();
                $mcp->assertJsonPath('result.isError', false);
                $data = json_decode($mcp->json('result.content.0.text'), true, flags: JSON_THROW_ON_ERROR);
                expect($data['operation']['id'])->toBe($operation->id);
                expect(Activity::query()->where('command', 'project:pr-merge')->count())->toBe($before + 1);
            };
            $replay();
            if ($owner === 'rust') {
                config(['orbit.rust_socket' => $fixture.'/absent.sock']);
                $down = $this->postJson($path, $input, $headers)->assertStatus(503)
                    ->assertJsonPath('error.code', 'project.gateway_unavailable');
                expect(Activity::query()->where('request_id', $down->headers->get('X-Orbit-Request-Id'))
                    ->where('command', 'project:pr-merge')->count())->toBe(1);
                config(['orbit.rust_families' => '', 'orbit.rust_socket' => '']);
                $replay();
            }

            $run = (string) Str::uuid();
            $operation->update(['state' => [...$operation->state, 'swamp_run_id' => $run]]);

            $callback = '/api/v1/direct-operations/'.$operation->id.'/github-token';
            $this->postJson($callback, ['run_id' => (string) Str::uuid(), 'purpose' => 'pull_request'])->assertStatus(409);
            $serve->frames = [];
            $serve->answer = null;
            $issued = $this->postJson($callback, ['run_id' => $run, 'purpose' => 'pull_request'])->assertOk();
            $issued->assertJsonPath('data.execution_secrets.write_token', $operation->input['execution_secrets']['write_token']);
            $copy = collect($serve->frames)->sole('type', 'vault.put');
            $env = [
                'GH_TOKEN' => $copy['payload']['value'],
                'GH_CONFIG_DIR' => $fixture.'/gh-'.$owner,
                'GH_PROMPT_DISABLED' => '1',
                'GH_NO_UPDATE_NOTIFIER' => '1',
                'HTTPS_PROXY' => 'http://127.0.0.1:'.$port,
                'NO_PROXY' => '',
                'SSL_CERT_FILE' => $fixture.'/ca.crt',
                'ORBIT_PATH' => 'repos/nckrtl/launch/pulls/42/merge',
                'ORBIT_HEAD' => $head,
                'ORBIT_MERGE_MODE' => 'squash',
            ];
            $squash = projectForgeCommand('operation-task-pr-merge', 'Enqueue or squash on expected head', $env, shortenWait: true);
            $received = $mode === 'receipt';
            expect($squash->getExitCode())->toBe($received ? 0 : 124);
            $outputs = ['exitCode' => $squash->getExitCode(), 'stdout' => trim($squash->getOutput())];
            expect(projectForgeCommand('task-github-cleanup', 'Revoke the token', $env)->getExitCode())->toBe(0);
            $write = Http::withToken($env['GH_TOKEN'])->baseUrl('https://api.github.com');
            expect($write->get('/installation/repositories')->status())->toBe(401);

            $status = $received ? 'succeeded' : 'failed';
            if (! $received) {
                $operation->update(['state' => [...$operation->state, 'native_failure' => [
                    'failed_step' => 'Enqueue or squash on expected head', 'detail' => 'Enqueue or squash on expected head timed out after 1s', 'stderr_recorded' => false,
                ]]]);
            }
            projectForgeSettle($serve, $operation, $run, $status, [
                ['name' => 'merge', 'steps' => [['name' => 'Enqueue or squash on expected head', 'status' => $status, 'outputs' => $outputs]]],
                ['name' => 'cleanup', 'steps' => [['name' => 'Clean up the token', 'status' => 'succeeded'],
                    ['name' => 'Confirm the merge', 'status' => $status]]],
            ]);
            if ($proof !== null) {
                if ($mode === 'timeout-open') {
                    $proof->assertNoStart();
                } else {
                    $proof->deliverStart($operation);
                }
            }

            $public = $this->getJson('/api/v1/operations/'.$operation->id)->assertOk();
            if ($mode !== 'timeout-open') {
                $public->assertJsonPath('data.error', null);
            }
            $comparison[$owner] = [$public->json('data.status'), $public->json('data.result'), $operation->fresh()->error_code];
            $events = array_map(static fn (string $line): string => json_decode($line, true, flags: JSON_THROW_ON_ERROR)['event'],
                explode("\n", trim($server->getOutput())));
            expect(array_values(array_intersect($events, ['write_issue', 'scope_read', 'expected_head_put', 'write_revoke'])))
                ->toBe(['write_issue', 'scope_read', 'expected_head_put', 'write_revoke']);
            expect(count(array_filter($events, static fn (string $event): bool => $event === 'merge_pr_read')))
                ->toBe($received ? 1 : 2);
            if (! $received) {
                expect(array_search('write_revoke', $events, true))->toBeLessThan(array_keys($events, 'merge_pr_read', true)[1]);
            }
        } finally {
            $server->stop(1);
            @unlink($ready);
        }
    }

    expect($comparison['rust'])->toBe($comparison['stock']);
    if ($mode === 'timeout-open') {
        expect($comparison['stock'])->toBe(['failed', ['error_code' => 'tasks_pr.merge_refused'], 'tasks_pr.merge_refused']);
    } else {
        expect($comparison['stock'])->toBe(['succeeded', [
            'pull_request_number' => 42, 'head_sha' => $head, 'merged' => true, 'merge_sha' => $sha,
        ], null]);
    }
})->with(['receipt', 'timeout-merged', 'timeout-open']);

it('compares Project maintenance from the native forge reads', function (string $kind): void {
    $fixture = getenv('PROJECT_PROOF_FORGE');
    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    if ($fixture === false || $socket === false) {
        $this->markTestSkipped('Run this proof with project/run-public-pair.');
    }

    Queue::fake();
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $project = new Project(['name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check', 'maintenance' => true]);
    $project->forceFill(['id' => 32])->save();
    $previous = str_repeat('a', 40);
    $head = str_repeat('b', 40);
    $url = 'https://github.com/nckrtl/launch/pull/43';
    $inspection = ProjectInspection::query()->create([
        'project_id' => 32, 'source_commit' => $previous,
        'manifests' => ['[".","composer","composer"]' => ['composer.json' => $previous, 'composer.lock' => $previous],
            '[".","npm","bun"]' => ['bun.lock' => $previous, 'package.json' => $previous]],
        'sources' => [], 'targets' => [], 'blocked' => [], 'inspected_at' => now(), 'registry_checked_at' => now(),
    ]);
    $group = Task::topLevel()->create([
        'project_id' => 32, 'title' => 'Watch a PR', 'brief' => 'A group without maintenance.',
        'status' => 'todo', 'orchestration' => 'external', 'implementer_model' => 'claude-opus-5-5', 'reviewer_model' => 'claude-opus-5-5',
        'watched_pr_url' => $url, 'watched_pr_state' => 'open',
    ]);
    if ($kind === 'project.observe') {
        app(TaskExtensionState::class)->enable();
        Setting::withoutEvents(fn () => Setting::query()->create([
            'scope_type' => SettingScopeType::Gateway, 'scope_id' => 0, 'key' => ScheduledProjectMaintenance::StateKey, 'is_secret' => false,
            'value' => json_encode(['admissions' => ['32:routine' => ['key' => '32-routine-2026-11-02']]], JSON_THROW_ON_ERROR),
        ]));
    }
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization',
        'https://github.com/apps/gate', file_get_contents($fixture.'/forge.key')));
    $serve = new HandshakeCountingServe;
    app()->instance(WebSocketClient::class, $serve);
    config(['swamp.address' => '127.0.0.1', 'swamp.ca_path' => $fixture.'/ca.crt',
        'swamp.run_token' => 'fixture-run', 'swamp.read_token' => 'fixture-read']);

    $comparison = [];
    foreach (['stock', 'rust'] as $owner) {
        $ready = $fixture.'/ready-'.$owner;
        $server = new Process(['python3', $fixture.'/forge-fixture.py', $ready,
            '--cert', $fixture.'/forge.crt', '--key', $fixture.'/forge.key']);
        $server->start();
        try {
            for ($attempt = 0; $attempt < 100 && ! is_file($ready) && $server->isRunning(); $attempt++) {
                usleep(10000);
            }
            $port = (int) file_get_contents($ready);
            expect($port)->toBeGreaterThan(0);
            Http::globalOptions(['verify' => $fixture.'/ca.crt', 'proxy' => '',
                'curl' => [CURLOPT_CONNECT_TO => ['api.github.com:443:127.0.0.1:'.$port]]]);
            $proof = $owner === 'rust' ? ProjectWorkerProof::connect($socket, $kind) : null;

            if ($kind === 'project.detect') {
                $admission = $this->postJson('/api/v1/projects/32/maintenance/inspect')->assertAccepted();
                $operation = Operation::query()->findOrFail($admission->json('data.id'));
            } else {
                $minute = $owner === 'stock' ? '30' : '31';
                app(ScheduledProjectMaintenance::class)->applyScheduled(ScheduledProjectMaintenance::Workflow,
                    ['id' => 'fixture-tick-'.$minute, 'startedAt' => "2026-11-04T10:{$minute}:00Z", 'status' => 'succeeded'],
                    ['tick_json' => json_encode(['projects' => [['id' => 32, 'repository' => 'github.com/nckrtl/launch',
                        'default_branch' => 'main', 'check' => 'composer check',
                        'keys' => ['routine' => '32-routine-2026-11-02', 'observe' => "32-observe-2026-11-04T10:{$minute}"]]]], JSON_THROW_ON_ERROR)]);
                $operation = Operation::query()->where('kind', $kind)->latest('id')->firstOrFail();
            }
            $run = (string) Str::uuid();
            $operation->update(['state' => [...$operation->state, 'swamp_run_id' => $run]]);
            $serve->frames = [];
            $intent = app(DirectOperation::class)->projection($operation)->input($operation)['intent'];
            $copy = collect($serve->frames)->sole('type', 'vault.put')['payload']['value'];
            $env = ['HTTPS_PROXY' => 'http://127.0.0.1:'.$port, 'https_proxy' => false, 'NO_PROXY' => '', 'no_proxy' => false,
                'SSL_CERT_FILE' => $fixture.'/ca.crt', 'CURL_CA_BUNDLE' => $fixture.'/ca.crt'];
            $root = $fixture.'/tree/'.$run;
            if ($kind === 'project.detect') {
                $read = projectForgeCommand('project-maintenance-inspect', 'Read the manifest SHAs',
                    [...$env, 'ORBIT_AUTHORIZATION' => $copy, 'ORBIT_REPOSITORY' => $intent['repository'], 'ORBIT_BRANCH' => 'main', 'ORBIT_FILES' => $root]);
                expect($read->getExitCode())->toBe(0);
                $args = ['project' => $intent['project'], 'commit' => trim($read->getOutput()), 'root' => $root, 'previous' => $intent['previous']['manifests']];
                $readEvents = ['head_read', 'tree_read'];
            } else {
                $read = new Process(['timeout', '10', 'gh', 'pr', 'view', $url, '--json', 'number,url,headRefOid,state'], env: [
                    ...$env, 'GH_TOKEN' => $copy, 'GH_CONFIG_DIR' => $fixture.'/gh-watch-'.$owner, 'GH_PROMPT_DISABLED' => '1',
                ]);
                expect($read->run())->toBe(0);
                $args = ['project' => $intent['project'], 'groups' => $intent['groups'], 'urls' => $intent['pr_urls'], 'previous_pr' => [],
                    'readings' => ['pr-0' => ['status' => 'succeeded', 'outputs' => ['stdout' => trim($read->getOutput())]]]];
                $readEvents = ['watched_pr_read'];
            }

            $capture = new Process(['deno', 'run', '--no-config', '--cached-only', '--allow-read='.$root, '--allow-write='.$root,
                base_path('../../swamp/forge-captures.ts'), $kind], input: json_encode($args, JSON_THROW_ON_ERROR), timeout: 15);
            $capture->mustRun();
            $result = json_decode($capture->getOutput(), true, flags: JSON_THROW_ON_ERROR);
            if ($kind === 'project.detect') {
                expect($result['changed'])->toBe([])->and($result['fetch'])->toBe('');
            }
            $jobs = $kind === 'project.detect'
                ? [['name' => 'inspect', 'steps' => [
                    ['name' => 'Read the manifest SHAs', 'status' => 'succeeded'],
                    ['name' => 'Select the changed sources', 'status' => 'succeeded', 'outputs' => $result],
                ]]]
                : [['name' => 'observe', 'steps' => [
                    ['name' => 'Read the watched PRs', 'status' => 'succeeded', 'outputs' => ['evidence' => $result]],
                    ['name' => 'Refresh the findings index', 'status' => 'succeeded', 'outputs' => ['result' => [...$result['result'], 'findings_refresh' => ['status' => 'no_index']]]],
                ]]];
            projectForgeSettle($serve, $operation, $run, 'succeeded', $jobs);
            $proof?->deliverStart($operation);

            $comparison[$owner] = $this->getJson('/api/v1/operations/'.$operation->id)->assertOk()
                ->assertJsonPath('data.status', 'succeeded')->json('data.result');
            $events = array_map(static fn (string $line): string => json_decode($line, true, flags: JSON_THROW_ON_ERROR)['event'],
                explode("\n", trim($server->getOutput())));
            expect($events)->toBe(['read_issue', 'scope_read', ...$readEvents]);
            if ($kind === 'project.detect') {
                expect($inspection->fresh()->source_commit)->toBe($head);
                $inspection->refresh()->update(['source_commit' => $previous]);
            } else {
                expect($group->fresh()->watched_pr_state)->toBe('closed')->and($group->fresh()->watched_pr_number)->toBe(43);
                $group->refresh()->update(['watched_pr_state' => 'open', 'watched_pr_number' => null]);
            }
        } finally {
            $server->stop(1);
            @unlink($ready);
        }
    }

    expect($comparison['rust'])->toBe($comparison['stock']);
})->with(['project.detect']);
