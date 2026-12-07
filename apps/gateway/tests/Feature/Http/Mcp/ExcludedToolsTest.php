<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Http\Mcp\ToolManifest;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Route;

use function Pest\Laravel\getJson;
use function Pest\Laravel\postJson;
use function Pest\Laravel\withServerVariables;

uses(LazilyRefreshDatabase::class);

const EXCLUDED_UNUSABLE_MCP_TOOLS = [
    'github-token' => 'github:token',
    'copy-whoami' => 'copy:whoami',
    'copy-pull-request' => 'copy:pull-request',
    'copy-handoff' => 'copy:handoff',
    'agent-watch' => 'agent:watch',
    'agent-facts' => 'agent:facts',
    'operation-direct-certificate-sign' => 'operation:direct:certificate-sign',
    'operation-direct-executor-sign' => 'operation:direct:executor-sign',
    'operation-direct-github-token' => 'operation:direct:github-token',
    'operation-direct-primitive' => 'operation:direct:primitive',
    'operation-direct-private-material' => 'operation:direct:private-material',
    'operation-direct-process-install-member' => 'operation:direct:process-install-member',
    'operation-direct-result' => 'operation:direct:result',
    'operation-direct-route-hold' => 'operation:direct:route-hold',
    'operation-direct-route-release' => 'operation:direct:route-release',
    'operation-direct-secret-output' => 'operation:direct:secret-output',
    'operation-direct-seed-hold' => 'operation:direct:seed-hold',
    'operation-direct-show' => 'operation:direct:show',
];

describe('MCP excluded machine and forwarder tools', function (): void {
    it('omits container, copy, agent-secret, and direct-operation callback routes from the MCP manifest while keeping their HTTP routes', function (): void {
        $manifestNames = collect(ToolManifest::default()->definitions())->pluck('name')->all();

        foreach (EXCLUDED_UNUSABLE_MCP_TOOLS as $toolName => $routeName) {
            expect(Route::has($routeName))->toBeTrue("Expected HTTP route [{$routeName}] to remain registered.")
                ->and($manifestNames)->not->toContain($toolName);
        }

        // Guard against future routes under these internal prefixes leaking back into the MCP catalogue.
        foreach (Route::getRoutes()->getRoutes() as $route) {
            $name = $route->getName();
            if (! is_string($name)) {
                continue;
            }
            if ($name === 'github:token'
                || str_starts_with($name, 'copy:')
                || str_starts_with($name, 'agent:')
                || str_starts_with($name, 'operation:direct:')) {
                $operationId = str_replace(':', '-', $name);
                expect($manifestNames)->not->toContain($operationId);
            }
        }
    });

    it('never lists or dispatches excluded callback tools over /mcp while their HTTP endpoints still enforce their own credentials', function (): void {
        config(['app.url' => 'https://gateway.orbit']);
        $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'gateway-node',
            'status' => 'active',
            'platform' => 'linux',
            'wireguard_ip' => '10.44.0.2',
            'public_ssh_host' => '10.44.0.2',
            'user' => 'orbit',
        ]));
        $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
        withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);

        $tools = postJson('https://gateway.orbit/mcp', [
            'jsonrpc' => '2.0',
            'id' => 1,
            'method' => 'tools/list',
            'params' => (object) [],
        ])->assertOk()->json('result.tools');

        expect($tools)->toBeArray();
        $listed = is_array($tools) ? array_column($tools, 'name') : [];

        foreach (array_keys(EXCLUDED_UNUSABLE_MCP_TOOLS) as $toolName) {
            expect($listed)->not->toContain($toolName);
        }

        postJson('https://gateway.orbit/mcp', [
            'jsonrpc' => '2.0',
            'id' => 2,
            'method' => 'tools/call',
            'params' => ['name' => 'copy-whoami', 'arguments' => (object) []],
        ])->assertStatus(400)
            ->assertJsonPath('error.code', -32602);

        // Their HTTP routes remain active and enforce their own credentials.
        getJson('https://gateway.orbit/api/v1/github/token')->assertStatus(401)->assertJsonPath('error.code', 'github_token.key_invalid');
        getJson('https://gateway.orbit/api/v1/copy/whoami')->assertStatus(401)->assertJsonPath('error.code', 'copy.key_invalid');
        getJson('https://gateway.orbit/api/v1/agent/watch')->assertStatus(401)->assertJsonPath('error.code', 'agent.secret_required');
    });
});
