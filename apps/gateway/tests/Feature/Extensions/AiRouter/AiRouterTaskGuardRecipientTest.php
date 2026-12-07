<?php

declare(strict_types=1);

use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Orbit\Extensions\AiRouter\Domain\AiRouterSecrets;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterTaskGuardAdmission;

uses(LazilyRefreshDatabase::class);

function guardRecipientNode(string $name, ?string $recipient): Node
{
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.3',
        'public_ssh_host' => '10.44.0.3', 'user' => 'orbit',
    ]));
    if ($recipient !== null) {
        $node->forceFill(['executor_database_recipient' => $recipient])->save();
    }
    app(AiRouterState::class)->enable($node->id, 'services-valkey', 'http://10.44.0.3:8317', 'management', 'read', 'control');

    return $node->refresh();
}

it('seals the guard keys to the recipient recorded on the Node, never to an environment map', function (): void {
    $keys = sodium_crypto_box_keypair();
    $public = sodium_crypto_box_publickey($keys);
    $decoy = sodium_crypto_box_publickey(sodium_crypto_box_keypair());
    $node = guardRecipientNode('guard-recipient', base64_encode($public));
    config(['ai-router.executor_recipients' => [$node->id => base64_encode($decoy)]]);
    $steps = (new ReflectionMethod(RustAiRouterTaskGuardAdmission::class, 'credentials'))
        ->invoke(app(RustAiRouterTaskGuardAdmission::class), $node);
    $secrets = app(AiRouterSecrets::class);
    $task = $secrets->task();
    $anchor = $secrets->anchor('http://10.44.0.3:8317');

    expect($steps)->toBeArray()
        ->and(sodium_crypto_box_seal_open(base64_decode($steps['deliver-task']['input']['sealed']), $keys))->toBe($task)
        ->and(sodium_crypto_box_seal_open(base64_decode($steps['deliver-anchor']['input']['sealed']), $keys))->toBe($anchor)
        ->and($steps['deliver-task']['input']['recipient_path'])->toBe('/etc/orbit/executor/database.key')
        ->and(json_encode($steps))->not->toContain($task)->not->toContain($anchor);
});

it('refuses a signed guard install when the Node has no recipient', function (): void {
    $node = guardRecipientNode('guard-unkeyed', null);
    config(['ai-router.executor_recipients' => [
        $node->id => base64_encode(sodium_crypto_box_publickey(sodium_crypto_box_keypair())),
    ]]);
    $credentials = new ReflectionMethod(RustAiRouterTaskGuardAdmission::class, 'credentials');

    expect($credentials->invoke(app(RustAiRouterTaskGuardAdmission::class), $node))->toBeNull();

    $node->forceFill(['executor_database_recipient' => base64_encode(str_repeat('k', 31))])->save();
    expect($credentials->invoke(app(RustAiRouterTaskGuardAdmission::class), $node->refresh()))->toBeNull();

    $node->forceFill(['executor_database_recipient' => str_repeat('!', 43).'='])->save();
    expect($credentials->invoke(app(RustAiRouterTaskGuardAdmission::class), $node->refresh()))->toBeNull();
});
