<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\Power\InstanceSleep;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Infrastructure\Engine\EngineBus;
use Basis\Nats\Client;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

final class InstanceSleepFixture
{
    public const string GuestUuid = '1c351747-ca8e-4e78-b477-fdea3771dfbf';

    public static function install(): RustExecutorFixture
    {
        $plans = ['instance.sleep.r1'];
        $actions = ['sleep', 'incus.instance.read', 'executor.journal.read', 'systemd.unit.ensure'];
        $features = ['systemd.unit.ensure_at', 'systemd.unit.ensure_uuid', 'systemd.unit.ensure_reset_failed'];
        $path = DB::connection()->getDatabaseName();
        if (is_file($path) && ($store = stat($path)) !== false) {
            $fixture = new RustExecutorFixture($plans, $actions, $features);
            config(['orbit.rust_engine_socket' => '/test/engine.sock']);
            Http::fake(['*/engine/local-plans' => fn () => Http::response(['plans' => $fixture->plans,
                'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
            app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $fixture));
        } else {
            $fixture = RustExecutorFixture::install($plans, $actions, $features, test()->beforeApplicationDestroyed(...));
        }
        config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
        test()->mock(NodeReadBus::class)->shouldReceive('readAll')->andReturnUsing(
            static fn (int $node, array $orders): array => array_map(static fn (SignedExecutorOrder $order): array => [
                'status' => 'output', 'action' => 'incus.instance.read', 'operation' => $order->operation, 'target' => (string) $node,
                'stdout' => json_encode(['state' => 'present', 'config' => ['volatile.uuid' => self::GuestUuid]], JSON_THROW_ON_ERROR),
            ], $orders));
        test()->mock(MachineBus::class)->shouldReceive('publishStart')->byDefault();

        return $fixture;
    }

    /** @param array<string,mixed> $receipt */
    public static function settle(Operation $sleep, array $receipt, ?string $code = null): Operation
    {
        $now = now()->getTimestampMs();
        $sleep->forceFill(['status' => 'running', 'executor_result' => ['operation' => (string) $sleep->id, 'action' => 'sleep',
            'target' => (string) $sleep->target_id, 'delivery' => 'nats',
            'status' => $code === null ? 'done' : 'failed', ...($code === null ? ['receipt' => $receipt] : ['code' => $code])],
            'state' => [...$sleep->state, 'engine' => [...$sleep->state['engine'], 'started_ms' => $now,
                'finished_ms' => $now, 'receipt_outcome' => ['status' => $code === null ? 'succeeded' : 'failed']]]])->save();
        OperationEngineStep::query()->where('operation_id', $sleep->id)->where('name', 'sleep')
            ->update(['status' => $code === null ? 'done' : 'failed', 'error_code' => $code]);
        app(InstanceSleep::class)->applyReceipt($sleep);

        return $sleep->refresh();
    }

    /** @param array<string,mixed> $result */
    public static function historical(Instance $instance, array $result = ['sleep' => 'frozen'], bool $signed = false, ?string $code = null): Operation
    {
        if ($code === null || $code === InstanceSleep::IncompleteFreeze) {
            $instance->runtime()->update(['power_state' => 'stopped']);
        }

        return Operation::query()->create([
            'kind' => InstanceSleep::Kind, 'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $instance->node_id,
            'status' => $code === null ? 'succeeded' : 'failed', 'result' => $result, 'error_code' => $code,
            'input' => ['signed_power' => $signed], 'started_at' => now(), 'finished_at' => now(),
        ]);
    }
}
