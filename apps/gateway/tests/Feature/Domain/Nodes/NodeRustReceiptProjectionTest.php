<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Nodes\NodeConvergeResult;
use App\Domain\Nodes\RustNodeAgentRekey;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Http\Requests\Operations\StartsOperation;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

function nodeReceiptOutcome(Node $node, string $kind, array $input, string $status, ?string $failedStep = null): Operation
{
    $fence = OperationStore::lockKey('node', $node->id);
    $operation = app(OperationStore::class)->create($kind, 'node', $node->id, $node->id, $input, 'operator', null, $fence, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now(), 'state' => [
        'swamp_run_id' => EngineRun::runIdOf($operation->id),
        'engine' => [
            'owner' => 'rust', 'started_ms' => $now - 100, 'finished_ms' => $now,
            'receipt_plan' => ['kind' => $kind, 'fence' => $fence],
            'receipt_outcome' => ['status' => $status, 'timed_out' => false, 'failed_step' => $failedStep],
        ],
    ]])->save();

    return $operation;
}

function nodeReceiptTarget(): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->forceCreate([
        'name' => 'receipt-fixture', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7', 'user' => 'orbit', 'agent_secret_hash' => str_repeat('a', 64),
    ]));
}

it('promotes the proven pending key on success and keeps it pending on any other outcome', function (string $worker, bool $cancel): void {
    $node = nodeReceiptTarget();
    $next = str_repeat('b', 64);
    $node->forceFill(['agent_secret_pending_hash' => $next])->save();
    DB::table(RustNodeAgentRekey::Transfers)->insert(['node_id' => $node->id, 'verifier_hash' => $next, 'sealed' => 'sealed-fixture']);
    $operation = nodeReceiptOutcome($node, 'node.agent_rekey', ['_agent_rekey' => ['node_id' => $node->id, 'verifier_hash' => $next]], $worker, 'verify-key');
    if ($cancel) {
        $operation->forceFill(['cancel_requested_at' => now()])->save();
    }
    app(RustReceiptSettlement::class)->apply($operation->id);
    app(RustReceiptSettlement::class)->apply($operation->id);

    $success = $worker === 'succeeded' && ! $cancel;
    $node->refresh();
    expect($node->agent_secret_hash)->toBe($success ? $next : str_repeat('a', 64))
        ->and($node->agent_secret_pending_hash)->toBe($success ? null : $next)
        ->and($operation->refresh()->status->value)->toBe($cancel ? 'cancelled' : $worker)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(match (true) {
            $success => ['rekeyed' => true, 'restarted' => true],
            $cancel => [],
            default => ['rekeyed' => false, 'error_code' => 'operation.native_failed'],
        })
        ->and(DB::table(RustNodeAgentRekey::Transfers)->count())->toBe($success ? 0 : 1);
})->with([
    'verified' => ['succeeded', false],
    'check failed' => ['failed', false],
    'cancel before projection' => ['succeeded', true],
]);

it('leaves a key that settled elsewhere when a rekey succeeds later', function (?string $pending): void {
    $node = nodeReceiptTarget();
    $current = str_repeat('c', 64);
    $node->forceFill(['agent_secret_hash' => $current, 'agent_secret_pending_hash' => $pending])->save();
    $operation = nodeReceiptOutcome($node, 'node.agent_rekey', ['_agent_rekey' => ['node_id' => $node->id, 'verifier_hash' => str_repeat('b', 64)]], 'succeeded');
    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($node->refresh()->agent_secret_hash)->toBe($current)->and($node->agent_secret_pending_hash)->toBe($pending)
        ->and($operation->refresh()->status->value)->toBe('succeeded');
})->with(['promoted by the agent login' => null, 'replaced by a newer pending key' => str_repeat('d', 64)]);

it('keeps the key pending when the restarted agent crash-loops through its stability window', function (): void {
    $node = nodeReceiptTarget();
    $next = str_repeat('b', 64);
    $node->forceFill(['agent_secret_pending_hash' => $next])->save();
    DB::table(RustNodeAgentRekey::Transfers)->insert(['node_id' => $node->id, 'verifier_hash' => $next, 'sealed' => 'sealed-fixture']);
    $operation = nodeReceiptOutcome($node, 'node.agent_rekey', ['_agent_rekey' => ['node_id' => $node->id, 'verifier_hash' => $next]],
        'failed', 'verify-agent-stable');
    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($node->refresh()->agent_secret_hash)->toBe(str_repeat('a', 64))
        ->and($node->agent_secret_pending_hash)->toBe($next)
        ->and(DB::table(RustNodeAgentRekey::Transfers)->count())->toBe(1)
        ->and($operation->refresh()->status->value)->toBe('failed')
        ->and($operation->result)->toBe(['rekeyed' => false, 'error_code' => 'operation.native_failed'])
        ->and(json_encode($operation->state))->toContain('Check the Node agent');
});

it('uses the stock converge result and retains held digests only after the end checks pass', function (string $status, ?string $step): void {
    $node = nodeReceiptTarget();
    $digests = array_fill_keys(NodeConvergeResult::Skippable, str_repeat('c', 64));
    $operation = nodeReceiptOutcome($node, 'node.converge', ['_converge' => [
        'held_digests' => $digests, 'intent' => ['recorded_digests' => $digests, 'tools' => [], 'roles' => []],
    ]], $status, $step);
    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->status->value)->toBe($status)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result['digests'])->toBe($digests)
        ->and(array_column($operation->result['phases'], 'status'))->toBe(match ($step) {
            'verify-platform' => ['failed', 'skipped', 'skipped', 'skipped', 'skipped', 'skipped', 'skipped'],
            'verify-cli-file' => ['succeeded', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'failed'],
            default => ['succeeded', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'succeeded'],
        })
        ->and($node->refresh()->converge_digests)->toBe($status === 'succeeded' ? $digests : null);
})->with([
    'verified' => ['succeeded', null],
    'platform failed' => ['failed', 'verify-platform'],
    'CLI check failed' => ['failed', 'verify-cli-file'],
]);

function nodeReceiptHub(): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->forceCreate([
        'name' => 'receipt-hub', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
}

it('persists Hub step custody separately from the departing Node target', function (): void {
    $node = nodeReceiptTarget();
    $hub = nodeReceiptHub();
    $fence = OperationStore::lockKey('node', $node->id);
    $operation = app(OperationStore::class)->create('node.remove', 'node', $node->id, $node->id, [], 'operator', null, $fence, prepareNativeStart: false);

    app(RustReceiptPlan::class)->bind($operation, [
        'read-hub-link' => ['node' => $hub->id, 'action' => 'wireguard.link.read', 'input' => ['interface' => 'orbit'], 'expect' => ['up' => true]],
    ]);

    $step = OperationEngineStep::query()->where('operation_id', $operation->id)->sole();
    expect($operation->refresh()->node_id)->toBe($node->id)
        ->and($operation->lock_key)->toBe($fence)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($step->node_id)->toBe($hub->id)
        ->and($step->target)->toBe((string) $hub->id)
        ->and(data_get($operation->state, 'engine.receipt_plan.steps.read-hub-link.node'))->toBe($hub->id);
});

it('settles removal through the stock projection and releases its publication hold', function (string $status, bool $timedOut, ?string $error, bool $offline = true): void {
    $node = nodeReceiptTarget();
    $node->update(['status' => 'removing']);
    $operation = nodeReceiptOutcome($node, 'node.remove', [
        '_node_removal' => ['node_id' => $node->id, 'name' => $node->name, 'roles' => [], 'route_ids' => []],
        'intent' => ['node_id' => $node->id, 'name' => $node->name, 'roles' => [], 'offline' => $offline,
            'preserved_on_node' => ['host-side WireGuard'], 'retained_on_node' => ['Orbit management SSH keys']],
    ], $status, 'verify-departing-dns');
    $state = $operation->state;
    $state['engine']['receipt_outcome']['timed_out'] = $timedOut;
    $operation->forceFill(['state' => $state])->save();
    $hub = nodeReceiptHub();
    expect(app(RoutePublicationHolds::class)->holdRun($operation, [$hub->id]))->toBeTrue();

    app(RustReceiptSettlement::class)->apply($operation->id);
    app(RustReceiptSettlement::class)->apply($operation->id);

    $succeeded = $status === 'succeeded';
    expect($operation->refresh()->status->value)->toBe($status)
        ->and($operation->error_code)->toBe($error)
        ->and($operation->lock_key)->toBeNull()
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeFalse()
        ->and($hub->fresh())->not->toBeNull();
    if ($succeeded) {
        expect($node->fresh())->toBeNull()
            ->and($operation->result)->toBe([
                'schema_version' => 1, 'node_id' => $node->id, 'name' => $node->name,
                'removed' => true, 'offline' => $offline, 'roles_shed' => [],
                // An online removal removed the departing artifacts: it lists only what Orbit preserves on purpose.
                'retained_on_node' => $offline ? ['host-side WireGuard', 'Orbit management SSH keys'] : ['host-side WireGuard'],
                'follow_up' => $offline ? 'Discard the Node or clear the reported retained artifacts when it is reachable.' : null,
            ]);

        return;
    }
    expect($node->refresh()->status->value)->toBe('failed')
        ->and($operation->result)->toBe($error === null ? [] : ['error_code' => $error]);
})->with([
    'verified' => ['succeeded', false, null],
    'verified online' => ['succeeded', false, null, false],
    'failed observation' => ['failed', false, 'operation.native_failed'],
    'cancelled' => ['cancelled', false, null],
    'settled timeout' => ['failed', true, 'operation.timed_out'],
]);

it('replays a deleted offline Node only for the authenticated caller with the saved request', function (): void {
    $target = nodeReceiptTarget();
    $caller = nodeReceiptHub();
    $body = ['offline' => true, 'force' => true];
    $headers = ['Idempotency-Key' => 'offline-removal-replay'];
    $fingerprint = app(OperationRequestFingerprint::class)->make(
        $caller, 'node:remove', ['node' => $target], json_encode($body, JSON_THROW_ON_ERROR), new StartsOperation('node.remove'),
    );
    $operation = app(OperationIdempotency::class)->under('node.remove', $headers['Idempotency-Key'], $fingerprint,
        fn (): Operation => nodeReceiptOutcome($target, 'node.remove', ['offline' => true, 'caller_node_id' => $caller->id], 'succeeded'));
    $operation->forceFill(['status' => OperationStatus::Succeeded, 'lock_key' => null])->save();
    $target->deleteQuietly();
    $path = '/api/v1/nodes/'.$target->id;

    $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip]);
    $this->deleteJson($path, $body, $headers)->assertAccepted()->assertJsonPath('data.id', $operation->id);
    $this->deleteJson($path, ['offline' => true, 'force' => false], $headers)->assertConflict();
    $this->deleteJson($path, $body)->assertNotFound();

    $other = nodeReceiptTarget();
    $this->withServerVariables(['REMOTE_ADDR' => $other->wireguard_ip]);
    $this->deleteJson($path, $body, $headers)->assertNotFound();
});
