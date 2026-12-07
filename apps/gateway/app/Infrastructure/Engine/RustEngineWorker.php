<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\Engine;
use App\Domain\Engine\RustHostControl;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Fleet\RustFleetReboot;
use App\Domain\GatewayReleases\RustRetainedRelease;
use App\Domain\Instances\Deployment\RustHostDeploy;
use App\Domain\Instances\Deployment\RustRetainedRollback;
use App\Domain\Instances\Environment\ContainerConnectionEnvironment;
use App\Domain\Instances\Environment\RustInstanceEnvironmentSync;
use App\Domain\Instances\Power\InstanceStart;
use App\Domain\Instances\Power\RustInstanceStart;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Instances\RustInstanceDestroy;
use App\Domain\Instances\RustInstanceSettlement;
use App\Domain\Nodes\RustNodeRoleRelocateAdmission;
use App\Domain\Nodes\RustNodeSshPlan;
use App\Domain\Nodes\RustWorkerKnownHosts;
use App\Domain\Tasks\TaskRustForge;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;
use Illuminate\Support\Str;
use RuntimeException;

/** The PHP durable consumer acknowledges a Rust-owned delivery only after the worker commits it. */
final readonly class RustEngineWorker
{
    public const int CredentialAdmissionGraceSeconds = 30;

    private const string Owner = 'rust';

    public static function owns(Operation $operation): bool
    {
        $engine = $operation->state['engine'] ?? null;

        return is_array($engine) && ($engine['owner'] ?? null) === self::Owner;
    }

    /** These engine graphs have a recovery loop in the private worker. Native Swamp runs keep PHP recovery. */
    public static function recovers(Operation $operation): bool
    {
        return Engine::owns($operation) && (RustHostControl::owns($operation)
            || (self::owns($operation) && in_array($operation->kind, [
                'firewall.allow', 'firewall.deny', 'firewall.remove', 'firewall.migrate',
                'route.create', 'route.update', 'route.destroy', 'route.caddy_converge', 'route.target_set',
                'analytics.disable',
            ], true)));
    }

    public function supportsLocalPlan(string $plan): bool
    {
        $socket = config()->string('orbit.rust_engine_socket');
        $connection = DB::connection();
        $path = $connection->getDatabaseName();
        if ($socket === '' || $connection->getDriverName() !== 'sqlite' || ! is_file($path)
            || ! Schema::hasTable('rust_firewall_notices')) {
            return false;
        }
        clearstatcache(true, $path);
        $store = stat($path);
        if ($store === false) {
            return false;
        }
        try {
            $reply = $this->client($socket)->timeout(1)->get('http://127.0.0.1/engine/local-plans');
        } catch (ConnectionException) {
            return false;
        }

        return $reply->ok() && $reply->json('store.device') === $store['dev'] && $reply->json('store.inode') === $store['ino']
            && is_array($plans = $reply->json('plans')) && in_array($plan, $plans, true);
    }

    /** @return array<string, string>|null */
    public function metricsPackageVersions(int $node): ?array
    {
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            return null;
        }
        try {
            $reply = $this->client($socket)->timeout(5)->post('http://127.0.0.1/engine/metrics/packages', ['node' => $node]);
        } catch (ConnectionException) {
            return null;
        }

        return $reply->ok() ? ValidatedData::stringMap($reply->json()) : null;
    }

    public function databaseWriteDrain(int $operation): string
    {
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            return 'unconfirmed';
        }
        try {
            $reply = $this->client($socket)->timeout(15)->post('http://127.0.0.1/engine/bus', [
                'kind' => 'database_write_drain', 'operation' => $operation,
            ]);
        } catch (ConnectionException) {
            return 'unconfirmed';
        }

        return match ($reply->ok() ? $reply->json('state') : null) {
            'stopped' => 'stopped',
            'visible' => 'visible',
            'login_unavailable' => 'login_unavailable',
            default => 'unconfirmed',
        };
    }

    /** @param array<string,mixed> $intent
     * @return list<array{name:string,node:int,target:string,action:string,after:list<string>,features:list<string>,budget_ms:int,resend_ms:int,success:string}>|null
     */
    public function roleRelocationManifest(array $intent, string $address): ?array
    {
        try {
            $reply = $this->client(config()->string('orbit.rust_engine_socket'))->timeout(3)
                ->post('http://127.0.0.1/engine/role-relocate/manifest', ['intent' => $intent, 'address' => $address]);
        } catch (ConnectionException) {
            return null;
        }
        $steps = $reply->json('steps');

        if (! $reply->ok() || $reply->json('plan') !== RustNodeRoleRelocateAdmission::Plan || ! is_array($steps) || ! array_is_list($steps)) {
            return null;
        }

        return array_map(static function (mixed $step): array {
            $row = ValidatedData::object($step);

            return [
                'name' => ValidatedData::string($row['name']), 'node' => ValidatedData::integer($row['node']),
                'target' => ValidatedData::string($row['target']), 'action' => ValidatedData::string($row['action']),
                'after' => ValidatedData::stringList($row['after']), 'features' => ValidatedData::stringList($row['features']),
                'budget_ms' => ValidatedData::integer($row['budget_ms']), 'resend_ms' => ValidatedData::integer($row['resend_ms']),
                'success' => ValidatedData::string($row['success']),
            ];
        }, $steps);
    }

    /** @param array<string, mixed> $payload */
    public function deliverIfOwned(int $operationId, string $endpoint, array $payload, ?string $kind = null): bool
    {
        $operation = Operation::query()->whereKey($operationId)->where('state->engine->owner', self::Owner)
            ->when($kind !== null, static fn ($query) => $query->where('kind', $kind))->first();
        if ($operation === null) {
            return false;
        }
        if ($endpoint === 'event' && $operation->status->terminal() && $operation->lock_key === null && self::recovers($operation)) {
            return true;
        }
        if (($endpoint === 'receipt' && RustLocalOperation::owns($operation) && ! RustLocalOperation::receivesReceipts($operation))
            || (RustInstanceAdmission::ownsComplete($operation) && ($endpoint === 'receipt' || $operation->status->terminal()))) {
            return true;
        }

        $retainedRelease = RustRetainedRelease::owns($operation) ? app(RustRetainedRelease::class) : null;
        if ($retainedRelease !== null) {
            if ($operation->status->terminal() || isset(ValidatedData::object($operation->state['engine'] ?? [])['finished_ms'])) {
                $retainedRelease->settle($operationId);

                return true;
            }
            if ($endpoint === 'event') {
                $retainedRelease->acquire($operation);
            }
        }

        // Ownership was fixed at admission. Route rollback or an absent worker must leave this delivery on JetStream.
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            throw new RuntimeException('engine.rust_worker_unavailable');
        }
        if ($endpoint === 'event' && $operation->kind === RustInstanceEnvironmentSync::Kind
            && ! app(RustInstanceEnvironmentSync::class)->publish($operation)) {
            return true;
        }
        if ($endpoint === 'event' && $operation->kind === ContainerConnectionEnvironment::Kind
            && ! app(ContainerConnectionEnvironment::class)->publish($operation)) {
            return true;
        }
        $hostDeploy = $operation->kind === 'instance.deploy' && RustReceiptPlan::owns($operation);
        if ($endpoint === 'event' && $hostDeploy) {
            app(RustHostDeploy::class)->prepare($operation);
            app(RustHostDeploy::class)->pump($operationId);
        }
        if ($endpoint === 'event' && $operation->kind === 'instance.rollback' && RustReceiptPlan::owns($operation)) {
            app(RustRetainedRollback::class)->prepare($operation);
        }
        if ($endpoint === 'event' && $operation->kind === InstanceStart::Kind && RustReceiptPlan::owns($operation)
            && ! app(RustInstanceStart::class)->prepare($operation)) {
            return true;
        }
        if ($endpoint === 'event' && ($payload['subject'] ?? null) === 'orbit.engine.deadline') {
            app(RustInstanceSettlement::class)->observePowerJournal($operationId, $operation->kind);
            if ((RustHostControl::owns($operation) || RustNodeSshPlan::owns($operation)) && ! $operation->status->terminal()) {
                $this->observeHostJournal($operation, $socket);
            }
            if (RustReceiptPlan::owns($operation)) {
                app(RustReceiptSettlement::class)->observeJournal($operation);
            }
        }
        if ($endpoint === 'event') {
            app(TaskRustForge::class)->prepare($operation);
        }
        $this->deliver($socket, $endpoint, $payload, $this->deliveryTimeout($operation));
        if ($hostDeploy && ($endpoint !== 'event' || $operation->current_step !== 'project-script')) {
            app(RustHostDeploy::class)->pump($operationId);
        }
        if (RustInstanceDestroy::owns($operation)) {
            while (app(RustInstanceDestroy::class)->resolveWithdrawal($operationId)) {
                $this->deliver($socket, 'event', ['subject' => 'orbit.engine.start', 'operation' => $operationId]);
            }
        }

        if ($retainedRelease !== null) {
            $retainedRelease->settle($operationId);

            return true;
        }

        if (RustReceiptPlan::nativeMember($operation)) {
            return true;
        }
        if (RustNodeSshPlan::owns($operation)) {
            app(RustNodeSshPlan::class)->settle($operationId);
        } elseif (RustFleetReboot::owns($operation)) {
            app(RustFleetReboot::class)->settle($operationId);
        } elseif (RustWorkerKnownHosts::owns($operation)) {
            app(RustWorkerKnownHosts::class)->settle($operationId);
        } elseif ($operation->kind !== 'instance.complete') {
            app(RustInstanceSettlement::class)->apply($operationId, $operation->kind);
        }
        if (RustReceiptPlan::owns($operation)) {
            app(RustReceiptSettlement::class)->apply($operationId);
        }

        return true;
    }

    /**
     * How long a delivery waits for the worker's answer. The worker runs the transition inside the request, Gateway-local steps
     * included, and a request this side stops waiting for is dropped mid-run: its step's result is never recorded, the event comes
     * again and the step runs again until the run budget. So the limit outlasts the slowest local step, a preview probe that fails
     * after three 5 s attempts (about 17 s), and stays below the engine consumer's 30 s ack wait, so a delivery never outlives
     * its message.
     */
    public const int DeliverySeconds = 25;

    private function deliveryTimeout(Operation $operation): int
    {
        return match (true) {
            RustNodeSshPlan::owns($operation) && $operation->kind === RustNodeSshPlan::Enrollment => 125,
            RustNodeSshPlan::owns($operation) => 105,
            $operation->kind === RustNodeRoleRelocateAdmission::Kind => 55,
            default => self::DeliverySeconds,
        };
    }

    /** @param array<string, mixed> $payload */
    private function deliver(string $socket, string $endpoint, array $payload, int $timeout = self::DeliverySeconds): void
    {
        try {
            $reply = $this->client($socket)->timeout($timeout)
                ->post('http://127.0.0.1/engine/'.$endpoint, $payload);
        } catch (ConnectionException) {
            throw new RuntimeException('engine.rust_worker_unavailable');
        }
        if ($endpoint === 'receipt' && $reply->status() === 422 && $reply->json('error.code') === 'engine.receipt_invalid') {
            throw new MalformedMessage('engine.receipt_invalid');
        }
        if ($reply->status() !== 204) {
            throw new RuntimeException('engine.rust_delivery_unconfirmed');
        }
    }

    private function observeHostJournal(Operation $operation, string $socket): void
    {
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('status', 'sent')
            ->whereNotNull('first_order_expires_ms')->first();
        if ($step === null || $step->first_sent_ms === null || Engine::nowMs() < $step->first_sent_ms + $step->budget_ms) {
            return;
        }
        try {
            $line = app(ExecutorJournalLookup::class)->find(
                $operation, $step->action, $step->first_sent_ms, $step->first_sent_ms,
                $operation->id.':'.$step->name, $step->target,
            );
        } catch (RuntimeException) {
            return;
        }
        if (is_array($line) && $this->client($socket)->timeout(RustNodeSshPlan::owns($operation) ? 105 : 10)
            ->post('http://127.0.0.1/engine/receipt', ['node' => $step->node_id, 'line' => $line])->status() !== 204) {
            throw new RuntimeException('engine.rust_delivery_unconfirmed');
        }
    }

    /**
     * Admits the scheduler's Vault sync on the worker, through the same credential admission as the public route: the worker builds
     * the catalogue and seals it. Returns the HTTP status, and the error code and reason of a refusal; status 0 when the worker
     * cannot be reached or its admission budget expires.
     *
     * @return array{status: int, id: int|null, code: string|null, reason: string|null}
     */
    public function admitScheduledVaultSync(int $gateway): array
    {
        $socket = config()->string('orbit.rust_engine_socket');
        if ($socket === '') {
            return ['status' => 0, 'id' => null, 'code' => null, 'reason' => null];
        }
        try {
            $reply = $this->client($socket)->timeout(10 + self::CredentialAdmissionGraceSeconds)->post('http://127.0.0.1/engine/credential-admission', [
                'request_id' => (string) Str::uuid(), 'caller' => $gateway, 'replay' => null,
                'operation' => ['kind' => 'vault', 'input' => ['action' => 'sync', 'scheduled' => true]],
            ]);
        } catch (ConnectionException) {
            return ['status' => 0, 'id' => null, 'code' => null, 'reason' => null];
        }
        if ($reply->requestTimeout()) {
            return ['status' => 0, 'id' => null, 'code' => null, 'reason' => null];
        }
        $id = $reply->json('data.id');
        $code = $reply->json('error.code');
        $reason = $reply->json('error.details.reason');

        return ['status' => $reply->status(), 'id' => is_int($id) ? $id : null,
            'code' => is_string($code) ? $code : null, 'reason' => is_string($reason) ? $reason : null];
    }

    private function client(string $socket): PendingRequest
    {
        return Http::withoutRedirecting()->connectTimeout(1)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]]);
    }
}
