<?php

declare(strict_types=1);

use App\Domain\Engine\RustLocalOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A Rust-owned Vault Operation, running under its fence, as the Rust admission records it. */
function rust_vault_operation(string $kind, string $plan): Operation
{
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $fence = OperationStore::lockKey('vault', $gateway->id);
    $operation = Operation::withoutEvents(fn (): Operation => Operation::query()->forceCreate([
        'operation_version' => 1, 'kind' => $kind, 'target_type' => 'vault', 'target_id' => $gateway->id, 'node_id' => $gateway->id,
        'lock_key' => $fence, 'input' => ['intent' => []], 'state' => [], 'child_versions' => [], 'status' => OperationStatus::Running,
        'sequence' => 1, 'attempts' => 0, 'triggered_by' => 'operator',
    ]));
    $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => [
        'owner' => 'rust', 'local_plan' => $plan, 'receipt_plan' => ['kind' => $kind, 'fence' => $fence],
        'deadline_ms' => 4_102_444_800_000, 'budget_seconds' => 600, 'start_pending' => false, 'vault_snapshot' => str_repeat('a', 64),
    ]]])->save();

    return $operation->refresh();
}

it('binds a Rust teardown to its own budget and deadline, so PHP never times it out and keeps its lock', function (): void {
    $operation = rust_vault_operation('vault.teardown', 'vault.teardown.r1');

    expect(RustLocalOperation::binding($operation))->toBe(['deadline_ms' => 4_102_444_800_000, 'budget_seconds' => 600, 'start_pending' => false])
        ->and(OperationRunBudgets::seconds($operation))->toBe(600)
        ->and(OperationRunBudgets::deadline($operation)?->getTimestampMs())->toBe(4_102_444_800_000);
});

it('does not bind a teardown whose plan names another kind', function (): void {
    expect(RustLocalOperation::binding(rust_vault_operation('vault.teardown', 'vault.sync.r1')))->toBeNull();
});
