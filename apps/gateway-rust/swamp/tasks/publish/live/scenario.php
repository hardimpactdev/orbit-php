<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\NodeConvergeProjection;
use App\Domain\Nodes\NodeConvergeResult;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Models\TaskCheck;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;

if ($action === 'reconcile') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    return;
}
if ($action === 'bus') {
    file_put_contents($base.'/worker.seed', GatewayBus::gatewaySeed());
    $config = GatewayBus::config() ?? throw new RuntimeException('Fixture bus configuration unavailable.');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));
    return;
}
if ($action === 'capability') {
    $features = app(MachineBus::class)->nodeFeatures(210);
    exit(array_diff(['git.bundle.from_guest', 'git.ref.push_stable_base'], $features) === [] ? 0 : 1);
}
$fixture = json_decode(file_get_contents($base.'/fixture.json'), true, flags: JSON_THROW_ON_ERROR);
foreach ([
    [209, 'proof-gateway', '10.45.0.1', 'gateway'],
    [210, 'proof-app-dev', '10.45.0.2', 'app-dev'],
    [211, 'proof-caller', '127.0.0.1', null],
] as [$id, $name, $address, $role]) {
    $node = new Node([
        'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
        'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]);
    $node->forceFill([
        'id' => $id,
        'instance_bridge' => $role === 'app-dev' ? '10.253.1.0/24' : null,
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => $fixture['host_key'],
    ]);
    Node::withoutEvents(fn () => $node->save());
    foreach ($role === 'gateway' ? ['gateway', 'swamp', 'vpn'] : array_filter([$role]) as $assigned) {
        $node->roles()->create(['role' => $assigned, 'status' => 'active']);
    }
}

// Settle the fixture's executor report through the same projection as a Node converge.
$recipients = json_decode(file_get_contents(__DIR__.'/executor.recipient.json'), true, flags: JSON_THROW_ON_ERROR);
$converge = Operation::query()->create([
    'kind' => 'node.converge', 'target_type' => 'node_footprint', 'target_id' => 210, 'node_id' => 210,
    'status' => 'running', 'input' => ['_converge' => ['intent' => []]],
    'state' => ['swamp_run_id' => 'publish-proof-converge'],
]);
$converge = app(NodeConvergeProjection::class)->apply($converge, [
    'run_id' => 'publish-proof-converge', 'status' => 'succeeded',
    'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
    'result' => [
        'outcome' => 'succeeded', 'changed' => 0, 'elapsed_seconds' => 0, 'cleanup_complete' => true,
        'tools' => [], 'browser_trust' => [], 'digests' => [],
        'executor_database_recipient' => $recipients[210],
        'phases' => array_map(static fn (string $name): array => [
            'name' => $name, 'status' => 'succeeded', 'changed' => 0, 'elapsed_seconds' => 0,
        ], ['input', ...NodeConvergeResult::Skippable, 'check']),
    ],
]);
if ($converge->status !== OperationStatus::Succeeded || Node::query()->findOrFail(210)->executor_database_recipient !== $recipients[210]) {
    throw new RuntimeException('Publish fixture converge did not record the executor recipient.');
}

foreach ([209, 210] as $serving) {
    NodeAccess::query()->create(['consumer_node_id' => 211, 'serving_node_id' => $serving]);
}

$project = Project::query()->create([
    'name' => 'Publish proof', 'slug' => 'publish-proof', 'repository_url' => 'https://github.com/example/proof.git',
    'default_branch' => 'main', 'task_check' => 'true',
]);
app(TaskExtensionState::class)->enable();
$group = Task::topLevel()->create([
    'project_id' => $project->id, 'title' => 'Publish proof', 'brief' => 'Compare a clean baseline.',
    'status' => 'running', 'orchestration' => 'external',
]);
$copy = new Instance([
    'project_id' => $project->id, 'node_id' => 210, 'name' => 'publish-proof-copy', 'checkout_path' => '/srv/workspace',
    'branch' => 'task-'.$group->id, 'starting_commit' => $fixture['start'],
    'status' => 'active', 'task_workspace_owner_id' => $group->id,
]);
$copy->id = $fixture['instance'];
Instance::withoutEvents(fn () => $copy->save());
$copy->runtime()->create([
    'node_id' => 210, 'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$copy->id,
    'bridge_address' => '10.253.1.10', 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
]);
$group->taskable()->associate($copy);
$group->save();
$task = Task::query()->create(['parent_id' => $group->id, 'position' => 1, 'title' => 'Checked work', 'brief' => 'Publish the candidate.', 'status' => 'todo']);
$check = TaskCheck::query()->create(['task_id' => $task->id, 'kind' => 'handoff', 'status' => 'passed', 'pid' => 1, 'process_started' => 'fixture',
    'head_before' => $fixture['start'], 'tree_before' => $fixture['start_tree'], 'head_after' => $fixture['head'], 'tree_after' => $fixture['tree'],
    'commit_sha' => $fixture['head'], 'exit_code' => 0, 'output' => '', 'started_at' => now(), 'finished_at' => now()]);
Operation::query()->create(['kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => 210,
    'input' => ['subtask' => $task->id, 'phase' => 'handoff', 'check_id' => $check->id], 'status' => 'succeeded', 'sequence' => 1, 'attempts' => 1,
    'result' => ['outcome' => 'passed', 'check_id' => $check->id, 'commit' => $fixture['head'], 'head' => $fixture['head'], 'tree' => $fixture['tree'], 'ci' => null]]);
app(GitHubAppStore::class)->put(new GitHubAppCredentials(19, 'fixture', 'fixture', 'example', 'Organization',
    'https://github.com/apps/fixture', file_get_contents(dirname($base).'/forge.key')));
file_put_contents($base.'/check', (string) $check->id);
file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
