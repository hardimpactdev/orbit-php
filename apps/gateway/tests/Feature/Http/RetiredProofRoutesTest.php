<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\TaskExtensionState;
use App\Http\Controllers\Api\RetiredProofController;
use App\Models\Activity;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

// ADR 0277: the proof routes are retired. For one release each answers 410 proof.retired and admits nothing.
const RETIRED_PROOF_PATHS = ['/api/v1/proof/run', '/api/v1/proof/verify', '/api/v1/proof/pool/drain', '/api/v1/proof/pool/resume'];

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
});

it('answers 410 proof.retired on every retired proof path and starts no Operation', function (string $path): void {
    $body = ['commit' => str_repeat('a', 40), 'command' => 'firewall:allow', 'group' => 1];

    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])
        ->postJson($path, $body, ['Idempotency-Key' => 'retired-'.md5($path)])
        ->assertStatus(410)
        ->assertJsonPath('error.code', RetiredProofController::Code)
        ->assertJsonPath('error.message', RetiredProofController::Message);

    expect(Operation::query()->whereIn('kind', ['proof.run', 'proof.verify', 'proof.command'])->count())->toBe(0)
        ->and(Activity::query()->count())->toBe(0);
})->with(RETIRED_PROOF_PATHS);

it('answers 410 whether or not the tasks extension is enabled', function (): void {
    app(TaskExtensionState::class)->enable();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])->postJson('/api/v1/proof/run')->assertStatus(410);

    app(TaskExtensionState::class)->disable();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2'])->postJson('/api/v1/proof/run')->assertStatus(410);
});

it('still refuses a caller that is not an active fleet peer', function (): void {
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.209'])->postJson('/api/v1/proof/run')->assertForbidden();
});

it('leaves no named proof route behind, so the API reference and the MCP tools drop them', function (): void {
    foreach (['proof:run', 'proof', 'proof:pool:drain', 'proof:pool:resume'] as $name) {
        expect(app('router')->getRoutes()->getByName($name))->toBeNull();
    }
});
