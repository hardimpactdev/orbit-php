<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustNodeSshPlan
{
    public const string Inventory = 'node.base_inventory';

    public const string Access = 'node.ssh_access_converge';

    public const string Enrollment = 'node.add';

    private const array Plans = [self::Inventory => 'node.base_inventory.executor.v1', self::Access => 'node.ssh_access_converge.linux.v1', self::Enrollment => 'node.add.existing_mac.v1'];

    /** The typed reads of the services inventory (docs/reference/rollout-base-inventory.md). */
    public const array InventoryActions = ['file.read', 'file.stat', 'file.private.match', 'platform.read', 'machine.kernel.read',
        'machine.boot.read', 'systemd.unit.read', 'systemd.unit.executable.read', 'systemd.unit.active_list', 'package.read',
        'docker.container.read', 'http.probe'];

    /** @var list<string> */
    public const array InventoryFeatures = ['file.read_content', 'file.read_entries', 'systemd.unit.read_runtime',
        'systemd.unit.read_stability', 'docker.container.read_presence', 'docker.container.read_runtime', 'http.probe.expect',
        'http.probe.status_mode'];

    /** The router profile's reads: the common ones and the netlink reads of its ruleset, WireGuard device and link.
     * @var list<string>
     */
    public const array RouterInventoryActions = ['file.read', 'file.stat', 'file.private.match', 'platform.read', 'machine.kernel.read',
        'machine.boot.read', 'systemd.unit.read', 'systemd.unit.executable.read', 'systemd.unit.active_list', 'package.read',
        'nft.ruleset.read', 'network.link.read', 'wireguard.device.read'];

    /** @var list<string> */
    public const array RouterInventoryFeatures = ['file.read_content', 'file.read_entries', 'systemd.unit.read_runtime',
        'systemd.unit.read_stability'];

    private const string Append = 'ssh.authorized_key.ensure';

    public static function owns(Operation $operation): bool
    {
        return isset(self::Plans[$operation->kind]) && RustEngineWorker::owns($operation) &&
            data_get($operation->state, 'engine.plan') === self::Plans[$operation->kind] && EngineRun::runIdOf($operation->id) === ($operation->state['swamp_run_id'] ?? null);
    }

    public static function accountHold(Node $node): string
    {
        return OperationStore::lockKey('node_authorized_keys', $node->id);
    }

    /** Both admissions hold the Node row while checking the other writer. */
    public static function assertAccountFree(Node $node, string $competingKind): void
    {
        if (Operation::query()->where('kind', $competingKind)->where('target_type', 'node')->where('target_id', $node->id)
            ->where(static fn (Builder $query) => $query->whereIn('status', OperationStatus::openValues())
                ->orWhereNotNull('lock_key')
                ->orWhere(static fn (Builder $timeout) => $timeout->where('status', OperationStatus::Failed)->whereNotNull('state->native_timeout')
                    ->whereNotNull('state->swamp_start')->whereNull('state->native_cancel_confirmed_at')
                    ->where(static fn (Builder $state) => $state->whereNull('state->native_timeout->native_terminal_status')
                        ->orWhere('state->native_timeout->native_terminal_status', 'unproven'))))
            ->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this account file.', 409);
        }
    }

    /**
     * @param  array<string,mixed>  $input
     * @param  array{control_node_id:int,public_key:string,target:array{name:string,node_id:int,host:string,user:string,port:int,host_keys:?list<string>}}  $ssh
     */
    public function admit(string $kind, Node $node, array $input, array $ssh, ?string $requestId): ?Operation
    {
        $pin = $node->ssh_host_fingerprint;
        $key = $node->ssh_host_key;
        $target = $ssh['target'];
        $control = $ssh['control_node_id'];
        if ((string) $control !== getenv('ORBIT_RUST_NODE_SSH_CONTROL_NODE')
            || $node->status->value !== 'active' || $node->platform !== 'linux' || $node->user !== 'orbit'
            || $node->id !== $target['node_id'] || $target['user'] !== $node->user || $target['port'] !== 22
            || filter_var($target['host'], FILTER_VALIDATE_IP) === false
            || ! is_string($key) || ! is_string($pin) || count($target['host_keys'] ?? []) !== 1
            || $pin !== 'SHA256:'.rtrim(base64_encode(hash('sha256', (string) base64_decode($key, true), true)), '=')) {
            return null;
        }
        $signingKey = config('orbit.executor.signing_key');
        $secret = is_string($signingKey) ? base64_decode(trim($signingKey), true) : false;
        if ($kind !== self::Access || (string) $node->id !== getenv('ORBIT_RUST_NODE_SSH_ACCESS_NODE')
            || ! is_string($secret) || strlen($secret) !== SODIUM_CRYPTO_SIGN_SECRETKEYBYTES
            || ! in_array(self::Append, app(EngineBus::class)->nodeTargetActions($node->id), true)
            || ! in_array(self::Append, app(EngineBus::class)->nodeActions($node->id), true)
            || ! app(ManagedNodeEligibility::class)->allows($node)) {
            return null;
        }
        if (! app(RustEngineWorker::class)->supportsLocalPlan(self::Plans[$kind])) {
            return null;
        }

        app(DirectOperation::class)->writer($kind);
        $input['rust_ssh'] = ['target' => $target, 'fingerprint' => $pin, 'public_key' => $ssh['public_key'], 'control_node_id' => $control];
        $input['rust_ssh']['signer_sha256'] = hash('sha256', sodium_crypto_sign_publickey_from_secretkey($secret));
        $store = app(OperationStore::class);
        $operation = $store->create($kind, 'node', $node->id, $node->id, $input, 'operator', $requestId,
            self::accountHold($node), prepareNativeStart: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }
        OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'append-authorized-key', 'node_id' => $node->id,
            'action' => self::Append, 'target' => (string) $node->id, 'after' => [], 'status' => 'pending', 'sends' => 0,
            'budget_ms' => 60_000, 'resend_ms' => 10_000]);
        $this->bind($store, $operation, $input);

        return $operation;
    }

    /** Whether the engine and the Node's executor can read this profile: `services` or `router`. */
    public function inventoryAvailable(int $node, string $profile = 'services'): bool
    {
        [$actions, $features] = match ($profile) {
            'services' => [self::InventoryActions, self::InventoryFeatures],
            'router' => [self::RouterInventoryActions, self::RouterInventoryFeatures],
            default => [null, null],
        };

        return $actions !== null && $features !== null
            && app(RustEngineWorker::class)->supportsLocalPlan(self::Plans[self::Inventory])
            && app(EngineBus::class)->supportsNodePlan($node, $actions, $features);
    }

    /**
     * Records the inventory Operation and binds it to the Rust engine. The agent verifiers, the current one and a rekey's
     * pending one, travel encrypted in the intent and leave it when the capture ends.
     *
     * @param  array<string,mixed>  $input
     * @param  array{node_id:int,profile:string,expected:object,websocket_port:int,backing_containers:list<string>}  $inventory
     * @param  array{0:string,1:?string}  $verifiers
     */
    public function admitInventory(Node $node, array $input, array $inventory, ?string $requestId, #[\SensitiveParameter] array $verifiers): Operation
    {
        app(DirectOperation::class)->writer(self::Inventory);
        $store = app(OperationStore::class);
        $operation = $store->create(self::Inventory, 'node', $node->id, $node->id, $input, 'operator', $requestId, null, prepareNativeStart: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }
        $input['inventory'] = [...$inventory,
            'verifiers' => Crypt::encryptString(json_encode([$operation->id, $node->id, $verifiers], JSON_THROW_ON_ERROR))];
        $this->bind($store, $operation, $input);

        return $operation;
    }

    /** @param array{mode:string,candidate:array<string,mixed>} $spec */
    public function selectsEnrollment(Node $node, array $spec): bool
    {
        if ($spec['mode'] !== 'macos' || getenv('ORBIT_RUST_NODE_ADD_NAME') !== $node->name
            || $spec['candidate']['ssh_jump_node_id'] !== null) {
            return false;
        }
        $control = getenv('ORBIT_RUST_NODE_SSH_CONTROL_NODE');

        return $control !== false && $control === (string) SwampNode::idOrNull()
            && app(RustEngineWorker::class)->supportsLocalPlan(self::Plans[self::Enrollment]);
    }

    public function createEnrollment(OperationStore $store, Node $node, ?string $requestId): Operation
    {
        app(DirectOperation::class)->writer(self::Enrollment);

        return $store->create(self::Enrollment, 'node', $node->id, $node->id, ['name' => $node->name],
            'operator', $requestId, OperationStore::lockKey('node', $node->id), prepareNativeStart: false);
    }

    /** @param array<string,mixed> $input */
    public function bind(OperationStore $store, Operation $operation, array $input): void
    {
        $now = now()->getTimestampMs();
        $store->change($operation, ['input' => $input, 'state' => [...($operation->state ?? []), 'swamp_run_id' => EngineRun::runIdOf($operation->id),
            'engine' => ['owner' => 'rust', 'plan' => self::Plans[$operation->kind], 'admitted_ms' => $now, 'deadline_ms' => $now + 120_000,
                'budget_seconds' => 120, 'start_pending' => true]]]);
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });
    }

    public function settle(int $id): void
    {
        DB::transaction(static function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if (! self::owns($operation) || $operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? null);
            if (! isset($engine['finished_ms'])) {
                return;
            }
            $outcome = ValidatedData::object($engine['node_outcome'] ?? null);
            $data = ['run_id' => EngineRun::runIdOf($id), 'status' => $outcome['status'],
                'started_at' => Carbon::createFromTimestampMs(ValidatedData::integer($engine['started_ms'] ?? null))->toIso8601ZuluString(),
                'finished_at' => Carbon::createFromTimestampMs(ValidatedData::integer($engine['finished_ms']))->toIso8601ZuluString(),
                'error_code' => $outcome['error_code'] ?? null, 'result' => $outcome['result'] ?? [],
                'failure' => isset($outcome['failed_step']) ? ['failed_step' => $outcome['failed_step'], 'detail' => 'The enrollment check failed.', 'stderr_recorded' => false] : null];
            app(DirectOperation::class)->projection($operation)->apply($operation, $data);
            unset($engine['node_outcome']);
            app(OperationStore::class)->change($operation->refresh(), ['state' => [...($operation->state ?? []), 'engine' => $engine]]);
        });
    }
}
