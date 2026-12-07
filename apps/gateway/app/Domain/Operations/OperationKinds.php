<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Domain\Executor\ExecutorProofOperation;

/**
 * The closed registry of operation kinds. A kind's name is `<family>.<verb>`; its target type is one word.
 */
final readonly class OperationKinds
{
    /**
     * Kinds the Gateway runs or closes itself, with no Swamp run: the WebSocket registry tasks, the executor proof, which closes when its
     * no-op result reaches its waiter, a nested-fleet clone's fleet wait, which runs only on the engine (InstanceFleetOperation), and
     * database reads and writes, which run on the executor through the Rust Gateway's `database` family.
     */
    private const array GatewayJobs = [
        'websocket.sync' => ['executor' => 'gateway'],
        'websocket.app_create' => ['executor' => 'gateway'],
        'websocket.app_destroy' => ['executor' => 'gateway'],
        'websocket.app_rotate' => ['executor' => 'gateway'],
        self::ConnLaunch => ['executor' => 'gateway'],
        'executor.proof' => ['executor' => 'gateway'],
        'executor.power_proof' => ['executor' => 'gateway'],
        'firewall.allow' => ['executor' => 'gateway'],
        'firewall.deny' => ['executor' => 'gateway'],
        'firewall.remove' => ['executor' => 'gateway'],
        'instance.fleet' => ['executor' => 'gateway'],
        'instance.finalize' => ['executor' => 'gateway'],
        'metrics.credentials_reset' => ['executor' => 'gateway'],
        'analytics.disable' => ['executor' => 'gateway'],
        'project.detect' => ['executor' => 'gateway'],
        'project.observe' => ['executor' => 'gateway'],
        'tasks.cancel' => ['executor' => 'gateway'],
        'tasks.maintenance_finish' => ['executor' => 'gateway'],
        'database.read' => ['executor' => 'gateway'],
        'database.write' => ['executor' => 'gateway'],
        'database_user.create' => ['executor' => 'gateway'],
    ];

    /** The form of every kind name, `<family>.<verb>` in lower case, such as `instance.deploy`. */
    public const string NamePattern = '/\A[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*\z/D';

    /** The form of every target type, one lower-case word, such as `instance`. */
    public const string TargetTypePattern = '/\A[a-z][a-z0-9_]*\z/D';

    public const string InstanceDeploy = 'instance.deploy';

    public const string InstanceRollback = 'instance.rollback';

    public const string TasksPublish = 'tasks.publish';

    public const string TasksCheck = 'tasks.check';

    public const string TasksProvision = 'tasks.provision';

    /** The turn of a task that runs in a copy of its Project's default Instance (docs/cli/task/copy-turn.mmd). */
    public const string TasksCopyTurn = 'tasks.copy_turn';

    public const string TasksSync = 'tasks.sync';

    public const string TasksPrReady = 'tasks.pr_ready';

    public const string TasksPrMerge = 'tasks.pr_merge';

    /** The merge of a pull request that no Task group watches; it targets its Project. */
    public const string ProjectPrMerge = 'project.pr_merge';

    public const string ConnLaunch = 'conn.launch';

    public const string ConnLaunchInspect = 'conn.launch_inspect';

    public const string ConnLaunchDispatch = 'conn.launch_dispatch';

    /** The exact native Operations each v1 Gateway coordinator can admit later, including cancellation and recovery. */
    public const array CoordinatorChildren = [
        self::ConnLaunch => [self::ConnLaunchInspect => 1, self::ConnLaunchDispatch => 1, 'instance.create' => 1,
            'instance.wake' => 1, 'instance.start' => 1, 'instance.complete' => 1, 'instance.sleep' => 1, 'instance.destroy' => 1],
    ];

    public const array PrivateConnKinds = [self::ConnLaunch, self::ConnLaunchInspect, self::ConnLaunchDispatch];

    /** The proof-only executor round trip on a Node (docs/reference/executor.md#the-proof-operation). Only {@see ExecutorProofOperation} creates it. */
    public const string ExecutorProof = 'executor.proof';

    /** The proof-only sleep/discard Operation on an Instance; production power flows do not call it. */
    public const string ExecutorPowerProof = 'executor.power_proof';

    /** The target type of every kind that changes an Instance, so they hold the same target. */
    public const string InstanceTarget = 'instance';

    /** All operations on a task group hold the same target. */
    public const string TaskGroupTarget = 'task_group';

    /** @return array<string,array<string,mixed>> Every kind: the direct declarations, the receipt-only kinds and the Gateway jobs. */
    public static function definitions(): array
    {
        $direct = app(DirectOperation::class);

        return $direct->definitions() + array_fill_keys($direct->receiptKinds(), ['receipt_only' => true]) + self::GatewayJobs;
    }

    /** @return array<string,mixed>|null */
    public function definition(string $kind): ?array
    {
        return self::definitions()[$kind] ?? null;
    }

    public static function supports(string $capability): bool
    {
        return $capability === 'secret_outputs';
    }

    public static function executor(string $kind): string
    {
        if (self::gatewayJob($kind)) {
            return 'gateway';
        }
        // A receipt-only kind runs on a Node's executor through the Rust engine; it has no Swamp workflow.
        if (app(DirectOperation::class)->receiptOnly($kind)) {
            return 'engine';
        }
        app(DirectOperation::class)->writer($kind);

        return 'swamp';
    }

    public function directOnly(string $kind): bool
    {
        return app(DirectOperation::class)->definition($kind) !== null;
    }

    /** The App-key operations and the WebSocket registry tasks stay inside the Gateway. */
    public static function gatewayJob(string $kind): bool
    {
        return isset(self::GatewayJobs[$kind]);
    }

    /** @return list<string> */
    public static function names(): array
    {
        return array_keys(self::definitions());
    }
}
