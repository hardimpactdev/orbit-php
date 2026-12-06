<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\TaskRustPublish;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('reads the publish recipient from the Node, never from an environment map', function (): void {
    $public = sodium_crypto_box_publickey(sodium_crypto_box_keypair());
    $decoy = sodium_crypto_box_publickey(sodium_crypto_box_keypair());
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'publish-recipient', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.71',
        'public_ssh_host' => '10.44.0.71', 'user' => 'orbit',
    ]));
    config(['orbit.rust_task_publish_recipients' => [$node->id => base64_encode($decoy)]]);
    $recipient = new ReflectionMethod(TaskRustPublish::class, 'recipient');

    expect($recipient->invoke(null, $node->id))->toBeNull();

    $node->forceFill(['executor_database_recipient' => base64_encode($public)])->save();
    expect($recipient->invoke(null, $node->id))->toBe($public);

    $node->forceFill(['executor_database_recipient' => base64_encode(str_repeat('k', 31))])->save();
    expect($recipient->invoke(null, $node->id))->toBeNull();

    $node->forceFill(['executor_database_recipient' => str_repeat('!', 43).'='])->save();
    expect($recipient->invoke(null, $node->id))->toBeNull();
});

it('refuses signed publication when the Node has no recipient', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'publish-unkeyed', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.72',
        'public_ssh_host' => '10.44.0.72', 'user' => 'orbit',
    ]));
    config(['orbit.rust_task_publish_recipients' => [
        $node->id => base64_encode(sodium_crypto_box_publickey(sodium_crypto_box_keypair())),
    ]]);
    $body = 'Publish this.';
    $commit = str_repeat('b', 40);
    $tree = str_repeat('c', 40);
    $start = str_repeat('a', 40);
    $run = '6b69badf-4f06-4f2e-82d7-21b62c1f587a';
    $operation = Operation::query()->create([
        'kind' => 'tasks.publish', 'target_type' => 'task_group', 'target_id' => 1, 'node_id' => $node->id,
        'status' => OperationStatus::Running, 'sequence' => 1, 'attempts' => 1, 'started_at' => now()->subMinute(),
        'input' => [
            'commit' => $commit, 'tree' => $tree, 'base' => 'main', 'branch' => 'task-1',
            'pull_request' => ['title' => 'Draft', 'body' => $body, 'draft' => true],
            'workspace' => ['runtime' => 'copy', 'branch' => 'task-1', 'snapshot_id' => 'snap', 'start' => $start, 'environment_path' => '.env'],
        ],
        'state' => [
            'swamp_run_id' => $run,
            'publish_read_provider' => ['number' => 7, 'url' => 'https://github.com/example/trial/pull/7', 'remote' => str_repeat('e', 40), 'created_at' => null],
        ],
    ]);
    $data = [
        'run_id' => $run, 'status' => 'succeeded',
        'started_at' => now()->subSeconds(30)->toIso8601String(), 'finished_at' => now()->subSeconds(10)->toIso8601String(),
        'result' => ['publish_identity' => json_encode([
            'head' => $commit, 'tree' => $tree, 'start' => $start, 'objects_sha256' => str_repeat('d', 64),
            'pull_body_sha256' => hash('sha256', $body),
        ], JSON_THROW_ON_ERROR)],
    ];

    $projected = app(TaskRustPublish::class)->qualified($operation, $data);

    expect($projected->error_code)->toBe('tasks.head_moved')
        ->and($projected->status)->toBe(OperationStatus::Failed);
});
