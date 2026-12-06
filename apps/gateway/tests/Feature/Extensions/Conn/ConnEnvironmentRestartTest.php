<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectType;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/../../Domain/Instances/ContainerInstanceHelpers.php';

it('retires both T3 restart routes and MCP tools while preserving historical Operations', function (): void {
    app(ExtensionStore::class)->set('conn', true);
    $node = containerDefaultNode();
    $project = containerDefaultProject(ProjectType::LaravelApp, '8.5');
    $instance = Instance::query()->create([
        'node_id' => $node->id, 'project_id' => $project->id, 'name' => 'default',
        'checkout_path' => '/workspace/default', 'root' => 'public', 'status' => 'active',
        'first_setup_pending' => false, 'source_is_laravel' => true,
    ]);
    $gateway = Node::query()->create([
        'name' => 'gateway-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]);
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);

    // Historical case input. Only the completed record is carried forward.
    $result = ['answer' => 'restarted', 'window_ms' => 250];
    $historical = Operation::query()->create([
        'kind' => 'conn.environment_restart', 'target_type' => 'instance', 'target_id' => $instance->id,
        'node_id' => $node->id, 'status' => OperationStatus::Succeeded, 'input' => [],
        'result' => $result, 'finished_at' => now(),
    ]);

    $this->postJson("/api/v1/conn/instances/{$instance->id}/t3-restart")
        ->assertNotFound()->assertJsonPath('error.code', 'http.404');
    $this->postJson("/api/v1/conn/nodes/{$node->id}/t3-restart")
        ->assertNotFound()->assertJsonPath('error.code', 'http.404');

    $tools = $this->postJson('/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/list'])
        ->assertOk()->json('result.tools');
    expect(array_column($tools, 'name'))
        ->toContain('conn-environment-renew')
        ->not->toContain('conn-environment-restart')
        ->not->toContain('conn-node-environments-restart');

    foreach (['conn-environment-restart' => ['instance' => $instance->id],
        'conn-node-environments-restart' => ['node' => $node->id]] as $tool => $arguments) {
        $this->postJson('/mcp', ['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call',
            'params' => ['name' => $tool, 'arguments' => $arguments]])
            ->assertBadRequest()
            ->assertJsonPath('error.code', -32602)
            ->assertJsonPath('error.message', fn (string $message) => str_starts_with($message, "Tool [{$tool}] not found."));
    }

    $this->getJson("/api/v1/operations/{$historical->id}")
        ->assertOk()
        ->assertJsonPath('data.id', $historical->id)
        ->assertJsonPath('data.kind', 'conn.environment_restart')
        ->assertJsonPath('data.status', 'succeeded')
        ->assertJsonPath('data.result', $result);
    expect(Operation::query()->pluck('id')->all())->toBe([$historical->id]);
});
