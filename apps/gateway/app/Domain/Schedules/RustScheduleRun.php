<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

/** Freezes a qualified host invocation under the ordinary Schedule admission transaction. */
final readonly class RustScheduleRun
{
    public const string Kind = 'schedule.run';

    /** Extra window past the Operation run budget so `observe` can capture `running` with `closing = true` and hand off to `retire`. */
    private const int ObserveCloseMarginSeconds = 60;

    private const array Actions = ['account.read', 'machine.boot.read', 'systemd.transient.exec.start', 'systemd.transient.exec.read', 'systemd.transient.exec.stop'];

    public function __construct(private RustReceiptPlan $worker, private StartOperationAction $operations, private ScheduleTargetResolver $targets) {}

    /** @param array<string,mixed> $input
     * @param  array{epoch:int,due_at:int}|null  $slot
     */
    public function admit(Schedule $schedule, array $input, string $owner, ?string $requestId, ?array $slot = null): ?Operation
    {
        if (isset($input['container']) || isset($input['production_control'])) {
            return null;
        }
        if ($owner === 'instance_schedules' && ($schedule->trigger !== ScheduleTrigger::Node
            || ! Instance::query()->with('node')->findOrFail($schedule->target_id)->placedOnAppDev())) {
            return null;
        }
        $runtime = $this->certified($schedule->host_node_id, RustScheduleCron::owns($schedule));
        if ($runtime === null) {
            return null;
        }
        try {
            $target = $this->targets->forSchedule($schedule);
        } catch (ScheduleOperationException) {
            return null;
        }
        if ($schedule->status !== LifecycleStatus::Active || $target->node->id !== $schedule->host_node_id) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule placement changed before admission.', 409);
        }
        if (RustScheduleCron::owns($schedule)) {
            $placement = DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->value('placement_hash');
            if ($placement !== RustScheduleCron::placementHash($target)) {
                return null;
            }
        }
        $reads = $this->worker->read($target->node->id, [
            'boot' => ['machine.boot.read', []],
            'account' => ['account.read', ['user' => $target->user]],
        ]);
        $account = $reads['account'] ?? [];
        $boot = $reads['boot']['boot_id'] ?? null;
        if (! is_string($boot) || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $boot) !== 1
            || ($account['state'] ?? null) !== 'present' || ($account['user'] ?? null) !== $target->user
            || ! is_int($uid = $account['uid'] ?? null) || $uid <= 0
            || ! is_int($gid = $account['gid'] ?? null) || $gid < 0
            || $target->shell === null || $target->workingDirectory === null || $target->group !== ($account['group'] ?? null)
            || $target->home !== ($account['home'] ?? null)) {
            return null;
        }

        $command = $schedule->command;
        if (! hash_equals(ValidatedData::string($input['command_hash']), hash('sha256', $command))) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule command changed before admission.', 409);
        }
        $launch = bin2hex(random_bytes(16));
        $operation = $this->operations->execute(self::Kind, $owner, $schedule->target_id, $target->node->id, $input,
            $slot === null ? 'operator' : 'schedule', $requestId, lockKey: 'schedule-run:'.$launch, start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }
        $identity = ['unit' => 'orbit-schedule-run-'.$launch.'.service', 'launch_id' => $launch, 'boot_id' => str_replace('-', '', $boot)];
        $start = [...$identity, 'profile' => $target->loginShell ? 'schedule-login' : 'schedule-nonlogin', 'profile_sha256' => $runtime['catalogue'],
            'account' => ['user' => $target->user, 'uid' => $uid, 'gid' => $gid, 'shell' => $target->shell],
            'working_directory' => $target->workingDirectory, 'runtime_seconds' => $schedule->timeout_seconds,
            'journal_identifier' => 'orbit-schedule-'.$schedule->id, 'budget_ms' => 3000,
            'stdin' => ['recipient' => $runtime['digest'], 'command_sha256' => $input['command_hash'], 'ciphertext' => null],
        ];
        $start['stdin']['ciphertext'] = self::seal($operation, $start, $runtime['public'], $command);
        $this->worker->bind($operation, [
            'start' => ['action' => 'systemd.transient.exec.start', 'input' => $start,
                'receipt_expect' => ['boot_id' => $identity['boot_id'], 'launch_id' => $launch]],
            'observe' => ['action' => 'systemd.transient.exec.read', 'input' => [...$identity, 'budget_ms' => 3000],
                'expect' => ['launch_id' => $launch], 'cleanup_after' => 'start',
                'budget_ms' => ($schedule->timeout_seconds + ScheduleFires::MarginSeconds + self::ObserveCloseMarginSeconds) * 1000,
                'resend_ms' => 1000],
            'retire' => ['action' => 'systemd.transient.exec.stop', 'input' => [...$identity, 'budget_ms' => 8000],
                'receipt_expect' => ['state' => 'stopped'], 'cleanup_after' => 'observe',
                'when' => ['step' => 'observe', 'expect' => ['launch_id' => $launch],
                    'expect_one_of' => ['state' => ['running', 'exited', 'timed_out', 'signalled']]],
                'input_from' => ['step' => 'observe', 'field' => 'invocation_id', 'target' => 'invocation_id']],
        ]);

        if (RustScheduleCron::owns($schedule)) {
            $definition = DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id);
            if ($definition->increment('last_fire_sequence') !== 1) {
                throw RustScheduleCron::unavailable();
            }
            DB::table('schedule_native_fires')->insert([
                'schedule_id' => $schedule->id, 'sequence' => $definition->value('last_fire_sequence'),
                'trigger_epoch' => $slot['epoch'] ?? null, 'due_at' => $slot['due_at'] ?? null,
                'operation_id' => $operation->id, 'disposition' => 'admitted',
            ]);
        }

        return $operation;
    }

    /** @return array{public:string,digest:string,catalogue:string}|null */
    public function certified(int $node, bool $owned = false): ?array
    {
        $encoded = self::recipient($node);
        $public = is_string($encoded) ? base64_decode($encoded, true) : false;
        if ($public === false || strlen($public) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES
            || base64_encode($public) !== $encoded || $public === str_repeat("\0", SODIUM_CRYPTO_BOX_PUBLICKEYBYTES)) {
            return null;
        }
        $digest = hash('sha256', $public);
        $catalogue = hash_file('sha256', resource_path('agent/schedule-transient-profiles.json'));
        if ($catalogue === false || ! $this->worker->available(self::Kind, $node, self::Actions, [
            'systemd.transient.exec.protected_stdin',
            'systemd.transient.exec.recipient.'.$digest,
            'systemd.transient.exec.catalogue.'.$catalogue,
        ], owned: $owned)) {
            return null;
        }

        return ['public' => $public, 'digest' => $digest, 'catalogue' => $catalogue];
    }

    /**
     * The Node's transient recipient (docs/reference/executor.md#the-transient-recipient-key): the public half its converge reported and
     * the Gateway recorded on the Node. ORBIT_SCHEDULE_TRANSIENT_RECIPIENTS is only a fallback for Nodes not yet converged; when both
     * name a key and they differ, the Node is not certified.
     */
    private static function recipient(int $node): ?string
    {
        $recorded = Node::query()->whereKey($node)->value('executor_transient_recipient');
        $map = json_decode(config()->string('orbit.schedule_transient_recipients'), true);
        $configured = is_array($map) && is_string($map[$node] ?? null) ? $map[$node] : null;
        if (is_string($recorded) && $configured !== null && ! hash_equals($recorded, $configured)) {
            return null;
        }

        return is_string($recorded) ? $recorded : $configured;
    }

    /** @param array<string,mixed> $input
     * @return array{blob:array{base64:string}}
     */
    private static function seal(Operation $operation, array $input, string $public, #[SensitiveParameter] string $command): array
    {
        $context = ['action' => 'systemd.transient.exec.start', 'step' => $operation->id.':start', 'node' => (string) $operation->node_id,
            'input' => $input];
        $private = json_encode(['context' => $context, 'command' => $command], JSON_THROW_ON_ERROR);
        try {
            $sealed = base64_encode(sodium_crypto_box_seal($private, $public));
        } finally {
            sodium_memzero($private);
        }

        return ['blob' => ['base64' => base64_encode($sealed)]];
    }
}
