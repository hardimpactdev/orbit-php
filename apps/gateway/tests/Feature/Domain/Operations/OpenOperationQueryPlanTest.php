<?php

declare(strict_types=1);

use App\Actions\Fleet\AdmitFleetRolloutAction;
use App\Domain\ConnServer\ConnServerRollout;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ToolConvergeIntent;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'plan-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit', 'ssh_host_key_type' => 'ssh-ed25519',
        'ssh_host_key' => 'fixture-public-key']));
    // The SQLite query plan of every read of the operations table that the callback runs.
    $this->plans = function (Closure $callback): array {
        $queries = [];
        DB::listen(static function (QueryExecuted $query) use (&$queries): void {
            if (str_starts_with(strtolower($query->sql), 'select') && str_contains($query->sql, 'from "operations"')) {
                $queries[] = $query;
            }
        });
        try {
            $callback();
        } catch (Throwable) {
        }

        return array_map(static fn (QueryExecuted $query): string => implode("\n", array_map(static fn (object $row): string => $row->detail,
            DB::select('EXPLAIN QUERY PLAN '.$query->sql, $query->bindings))), $queries);
    };
    // No read scans the table, and none walks every row of a kind through the kind index alone.
    $this->bounded = static function (array $plans): void {
        expect($plans)->not->toBeEmpty();
        foreach ($plans as $plan) {
            expect($plan)->not->toContain('SCAN operations')->not->toMatch('/\(kind=\?\)$/m');
        }
    };
});

// The fleet pass runs these reads inside its write transaction, on a ledger of tens of thousands of finished Operations with large
// inputs: each must reach the few open rows, or the rows of one Node, through an index rather than read the whole table.
it('reads the open fleet rollouts through an index (QueryPlan)', function (): void {
    $plans = ($this->plans)(fn () => AdmitFleetRolloutAction::open());

    ($this->bounded)($plans);
});

it('reads the holders of a role converge through indexes (QueryPlan)', function (): void {
    $plans = ($this->plans)(fn () => app(NodeWorkAdmission::class)->check('node.converge', $this->node->id,
        ['_converge' => ['intent' => ['release_roles_only' => true, 'automatic' => true]]]));

    ($this->bounded)($plans);
});

it('reads the automatic converges that Instance work waits for through indexes (QueryPlan)', function (): void {
    $plans = ($this->plans)(fn () => app(NodeWorkAdmission::class)->check('instance.deploy', $this->node->id, []));

    ($this->bounded)($plans);
});

it('reads open and lock-holding Tool writers through indexes during tool.update admission (QueryPlan)', function (): void {
    $plans = ($this->plans)(fn () => app(ToolConvergeIntent::class)->assertIdle($this->node->id, ['apt']));

    ($this->bounded)($plans);
    expect($plans)->toHaveCount(2);
});

it('reads Tool writers for policy mode changes and Conn Server rollouts through indexes (QueryPlan)', function (): void {
    $policyPlans = ($this->plans)(fn () => ToolConvergeIntent::hasWriters());
    $rolloutPlans = ($this->plans)(fn () => ToolConvergeIntent::hasWriters(
        static fn (Builder $query): Builder => $query->where('kind', ConnServerRollout::Kind),
    ));

    ($this->bounded)($policyPlans);
    ($this->bounded)($rolloutPlans);
});

it('admits POST /api/v1/tools/{tool}/update without scanning the operations ledger (QueryPlan)', function (): void {
    Queue::fake();
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control']);
    SwampNodeFixture::ensure();

    $this->node->update(['ssh_host_fingerprint' => 'SHA256:fixture', 'architecture' => 'x86_64']);
    $this->node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    NodeAccess::query()->create(['consumer_node_id' => $this->node->id, 'serving_node_id' => $this->node->id]);
    $manager = ToolManagerRecord::query()->create(['node_id' => $this->node->id, 'name' => 'apt', 'status' => 'active']);
    $tool = Tool::query()->create([
        'node_id' => $this->node->id, 'tool_manager_id' => $manager->id, 'package' => 'tree',
        'installed_version' => '1.0-1', 'status' => 'installed', 'owned' => true,
    ]);
    Operation::query()->create([
        'kind' => 'tool.update', 'target_type' => 'node_tools', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => 'succeeded', 'lock_key' => null, 'input' => ['manager' => 'apt', 'package' => 'tree'],
    ]);

    $response = null;
    $plans = ($this->plans)(function () use ($tool, &$response): void {
        $response = $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
            ->postJson("/api/v1/tools/{$tool->id}/update");
    });

    expect($response->status())->toBe(202);
    ($this->bounded)($plans);

    // A second concurrent update for the same manager is refused with 409 operation.target_busy, still through indexes.
    $busy = null;
    $busyPlans = ($this->plans)(function () use ($tool, &$busy): void {
        $busy = $this->withServerVariables(['REMOTE_ADDR' => $this->node->wireguard_ip])
            ->postJson("/api/v1/tools/{$tool->id}/update");
    });

    expect($busy->status())->toBe(409)
        ->and($busy->json('error.code'))->toBe('operation.target_busy');
    ($this->bounded)($busyPlans);
});

it('detects busy Tool writers across open status, retained lock keys, node converges, and Conn Server rollouts', function (): void {
    $intent = app(ToolConvergeIntent::class);

    // Finished unlocked Tool operation does not block admission or policy mode changes.
    Operation::query()->create([
        'kind' => 'tool.update', 'target_type' => 'node_tools', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => 'succeeded', 'lock_key' => null, 'input' => ['manager' => 'apt', 'package' => 'tree'],
    ]);
    $intent->assertIdle($this->node->id, ['apt']);
    expect(ToolConvergeIntent::hasWriters())->toBeFalse();

    // Terminal Tool operation that still holds its lock key blocks admission and policy mode changes.
    $locked = Operation::query()->create([
        'kind' => 'tool.update', 'target_type' => 'node_tools', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => 'failed', 'error_code' => 'operation.timed_out', 'lock_key' => 'node_tools:'.$this->node->id.':apt',
        'input' => ['manager' => 'apt', 'package' => 'tree'],
    ]);
    expect(ToolConvergeIntent::hasWriters())->toBeTrue()
        ->and(fn () => $intent->assertIdle($this->node->id, ['apt']))
        ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('operation.target_busy')->and($error->status)->toBe(409));
    $locked->update(['lock_key' => null]);

    // Open node.converge with tool_scope blocks Tool admission.
    $converge = Operation::query()->create([
        'kind' => 'node.converge', 'target_type' => 'node_footprint', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => 'running', 'lock_key' => null, 'input' => ['_converge' => ['tool_scope' => true]],
    ]);
    expect(ToolConvergeIntent::hasWriters())->toBeTrue()
        ->and(fn () => $intent->assertIdle($this->node->id, ['apt']))
        ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('operation.target_busy')->and($error->status)->toBe(409));
    $converge->update(['status' => 'succeeded']);

    // Open Conn Server rollout targeting this Node blocks conn-server scope and rollout re-entry.
    $rollout = Operation::query()->create([
        'kind' => ConnServerRollout::Kind, 'target_type' => 'fleet', 'target_id' => $this->node->id, 'node_id' => $this->node->id,
        'status' => 'running', 'lock_key' => ConnServerRollout::Kind,
        'input' => ['intent' => ['nodes' => [['node_id' => $this->node->id]]]],
    ]);
    expect(ToolConvergeIntent::hasWriters(static fn (Builder $query): Builder => $query->where('kind', ConnServerRollout::Kind)))->toBeTrue()
        ->and(fn () => $intent->assertIdle($this->node->id, ['conn-server']))
        ->toThrow(fn (ResourceOperationException $error) => expect($error->errorCode)->toBe('operation.target_busy')->and($error->status)->toBe(409));
    $rollout->update(['status' => 'succeeded', 'lock_key' => null]);
    expect(ToolConvergeIntent::hasWriters())->toBeFalse();
});
