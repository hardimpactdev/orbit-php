<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\Node;
use App\Models\Process;
use App\Support\ValidatedData;

/** The signed destroy plan for a Node's own app-dev Process. */
final readonly class RustProcessDestroy
{
    public const string Kind = 'process.destroy';

    private const int Budget = 20_000;

    public function __construct(private RustReceiptPlan $receipts, private ManagedNodeEligibility $managedNodes) {}

    /** @param array<string,mixed> $input */
    public static function eligible(Process $process, Node $node, array $input): bool
    {
        $runtime = $input['runtime'] ?? null;

        return $process->owner_type === Node::class && $process->owner_id === $node->id
            && $node->placementEnvironment() === 'development' && $node->roles->contains('role', RoleName::AppDev)
            && in_array($runtime, ['systemd', 'docker'], true) && $runtime === $process->runtime->value
            && $input['variant'] === $runtime && $input['on_demand'] === false && $input['preserve_record'] === false
            && ! isset($input['container']) && ! isset($input['vite_plan'])
            && ($input['vite'] ?? null) === null && ($input['directory'] ?? null) === null && ($input['production_control'] ?? null) === null
            && ! isset($process->runtime_config['preset']) && ! $process->isDevServerPreset() && $process->source_definition_id === null
            && ($runtime !== 'systemd' && ($input['retired_runtime'] ?? null) !== 'systemd' || ! GatewayHorizon::runs($process));
    }

    /**
     * @param  array<string,mixed>  $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(Process $process, array $input): array
    {
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        if (! self::eligible($process, $node, $input)) {
            return [];
        }

        $runtimes = [$process->runtime->value => ValidatedData::string($input['name'])];
        $retired = $process->retired_runtime;
        if ($retired !== null && $retired !== $process->runtime) {
            $runtimes[$retired->value] = ValidatedData::string($input['retired_name']);
        }

        $actions = ['process.environment.prune', 'file.read'];
        $features = ['file.read_root'];
        $read = $remove = [];
        foreach ($runtimes as $runtime => $name) {
            if ($runtime === 'systemd') {
                $actions = [...$actions, 'file.ensure', 'systemd.unit.ensure', 'systemd.manager.ensure', 'systemd.unit.read'];
                $features = [...$features, 'file.read.owned_revision', 'file.ensure.expected_revision', 'systemd.unit.ensure_guarded_stop',
                    'systemd.manager.ensure_force', 'systemd.unit.read_runtime'];
                [$unitRead, $unitRemove] = self::unit($name, $process->id, $process->systemd_activation_hash);
                $read += $unitRead;
                $remove += $unitRemove;
            } else {
                $actions = [...$actions, 'docker.container.read', 'docker.container.ensure'];
                $features = [...$features, 'docker.container.read_replay', 'docker.container.read_owner_labels', 'docker.container.expected_id'];
                [$containerRead, $containerRemove] = self::container($name, $process->id);
                $read += $containerRead;
                $remove += $containerRemove;
            }
        }

        // A fresh capability report can outlive a disconnected executor. A signed read checks it is answering now.
        if (! $this->managedNodes->allows($node)
            || ! $this->receipts->available(self::Kind, $node->id, $actions, $features, owned: true, revision: 2)
            || data_get($this->receipts->read($node->id, ['host' => ['file.read', ['path' => '/']]]), 'host.type') !== 'directory') {
            throw new ResourceOperationException('process.executor_unavailable', "Node [{$node->name}] cannot run the Process destroy on its executor.", 409);
        }

        return [...$read, ...$remove, 'prune-environment' => [
            'action' => 'process.environment.prune', 'input' => ['process_id' => $process->id], 'receipt_expect' => (object) [],
        ]];
    }

    /** @return array{array<string,array<string,mixed>>,array<string,array<string,mixed>>} */
    private static function unit(string $unit, int $id, ?string $legacyHash): array
    {
        $fragment = '/etc/systemd/system/'.$unit;
        $boot = '/etc/systemd/system/multi-user.target.wants/'.$unit;
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget, 'runtime' => true]];
        $unloaded = ['load_state' => 'not-found', 'unit_file_state' => '', 'main_pid' => 0, 'control_pid' => 0, 'control_group' => '', 'job' => ''];
        $pins = [
            'check-unit-file' => self::readOwned($fragment, ['type' => 'file', 'line' => "X-Orbit-Process-ID={$id}", 'legacy_sha256' => $legacyHash]),
            'check-boot-link' => self::readOwned($boot, ['type' => 'symlink', 'targets' => [$fragment, '../'.$unit]]),
        ];
        $guard = ['unit' => $unit, 'budget_ms' => 120_000, 'guarded_stop' => ['fragment' => ['path' => $fragment], 'boot_link' => ['path' => $boot]]];

        return [$pins, [
            'stop-unit' => ['action' => 'systemd.unit.ensure', 'input' => $guard, 'input_from' => [
                self::from('check-unit-file', 'revision', 'guarded_stop.fragment.revision'),
                self::from('check-boot-link', 'revision', 'guarded_stop.boot_link.revision'),
            ]],
            'remove-boot-link' => self::removePinned($boot, 'check-boot-link'),
            'remove-unit' => self::removePinned($fragment, 'check-unit-file'),
            'reload-manager' => ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]],
            'read-unloaded-unit' => [...$read, 'expect' => $unloaded, 'capture' => true],
            'clear-failed-cache' => ['action' => 'systemd.unit.ensure', 'input' => [
                ...$guard, 'guarded_stop' => ['fragment' => ['path' => $fragment, 'revision' => ''],
                    'boot_link' => ['path' => $boot, 'revision' => ''], 'reset_failed' => true],
            ], 'when' => ['step' => 'read-unloaded-unit', 'expect' => ['active_state' => 'failed']]],
            'verify-unit-path' => ['action' => 'file.read', 'input' => ['path' => $fragment], 'expect' => ['state' => 'absent']],
            'verify-boot-link' => ['action' => 'file.read', 'input' => ['path' => $boot], 'expect' => ['state' => 'absent']],
            'verify-unloaded-unit' => [...$read, 'expect' => $unloaded,
                'expect_one_of' => ['active_state' => ['inactive', 'unknown'], 'sub_state' => ['dead', 'unknown']]],
        ]];
    }

    /** @return array{array<string,array<string,mixed>>,array<string,array<string,mixed>>} */
    private static function container(string $name, int $id): array
    {
        $read = ['action' => 'docker.container.read', 'input' => ['name' => $name, 'timeout_seconds' => 60,
            'replay' => 'first', 'owner_labels' => ['orbit.process.id' => (string) $id]], 'receipt_expect' => (object) []];
        // The primitive deletes only the pinned ID and verifies both that ID and its name are absent. It keeps volumes.
        $remove = ['action' => 'docker.container.ensure', 'input' => ['name' => $name, 'state' => 'absent',
            'force' => true, 'expected_id' => null, 'timeout_seconds' => 60]];

        return [['check-container' => $read], [
            'remove-container' => [...$remove, 'when' => ['step' => 'check-container', 'expect' => ['state' => 'present']],
                'input_from' => self::from('check-container', 'id', 'expected_id')],
            'verify-absent-container' => [...$remove, 'when' => ['step' => 'check-container', 'expect' => ['state' => 'absent']]],
        ]];
    }

    /** @param array<string,mixed> $owner
     * @return array<string,mixed>
     */
    private static function readOwned(string $path, array $owner): array
    {
        return ['action' => 'file.read', 'input' => ['path' => $path, 'owned_revision' => $owner], 'receipt_expect' => (object) []];
    }

    /** @return array<string,mixed> */
    private static function removePinned(string $path, string $step): array
    {
        return ['action' => 'file.ensure', 'input' => ['path' => $path, 'state' => 'absent'],
            'input_from' => self::from($step, 'revision', 'expected_revision')];
    }

    /** @return array{step:string,field:string,target:string} */
    private static function from(string $step, string $field, string $target): array
    {
        return ['step' => $step, 'field' => $field, 'target' => $target];
    }

    public function stopSettled(int $node, string $unit): bool
    {
        $state = $this->receipts->read($node, ['unit' => ['systemd.unit.read', [
            'unit' => $unit, 'budget_ms' => 3_000, 'runtime' => true,
        ]]])['unit'] ?? [];

        return in_array($state['active_state'] ?? null, ['inactive', 'failed', 'unknown'], true)
            && ($state['main_pid'] ?? null) === 0 && ($state['control_pid'] ?? null) === 0
            && ($state['control_group'] ?? null) === '' && ($state['job'] ?? null) === '';
    }

    public static function failureCode(?string $code): ?string
    {
        return match ($code) {
            'owned_revision_conflict', 'unit.identity_conflict' => 'process.unit_foreign',
            'docker.container_owner_mismatch', 'docker.container_id_mismatch', 'docker.readback_mismatch' => 'process.container_foreign',
            'process.env_entry_invalid' => 'process.env_entry_invalid',
            default => null,
        };
    }
}
