<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\Power\AgentActivity;
use App\Domain\Instances\Power\InstanceAgentActivity;
use App\Models\Instance;
use Carbon\CarbonImmutable;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Throwable;

/**
 * The idle sleep's read of a container's T3 server (docs/reference/development-containers.md#sleep-and-wake): one
 * `GET /api/orchestration/shell` with the admin session the Gateway already holds and renews. Nothing is written in the container.
 * A connected client alone is no activity: Conn keeps a socket open to every server it knows and pings it.
 */
final readonly class ConnAgentActivity implements InstanceAgentActivity
{
    /** Run states in which a turn works. A turn in one of them keeps the Instance awake at any age. */
    private const array Working = ['preparing', 'queued', 'starting', 'running'];

    public function __construct(private ExtensionStore $extensions, private T3ServerClient $client) {}

    public function read(Instance $instance): ?AgentActivity
    {
        if (! $this->extensions->enabled('conn')) {
            return null;
        }
        // A reserved clone stays awake while its user types the first message, though its server has no thread yet.
        if (ConnReservations::holds($instance)) {
            return AgentActivity::held('conn_reservation');
        }
        $environment = ConnEnvironment::query()->where('instance_id', $instance->id)->first();
        if (! $environment instanceof ConnEnvironment) {
            return null;
        }
        try {
            return self::fromShell($this->client->shell($environment->url, $environment->admin_session));
        } catch (T3ServerException) {
            return AgentActivity::unreadable();
        }
    }

    /**
     * A turn runs when a thread's run is preparing, queued, starting or running, or waits for its own work. The last activity is the
     * newest user message, turn end, or blocking request that waits for the user: such a thread counts while its request is younger
     * than the window.
     *
     * @param  array<array-key, mixed>  $shell
     */
    public static function fromShell(array $shell): AgentActivity
    {
        $threads = $shell['threads'] ?? null;
        $archived = $shell['archivedThreads'] ?? [];
        if (! is_array($threads) || ! array_is_list($threads) || ! is_array($archived) || ! array_is_list($archived)) {
            return AgentActivity::unreadable();
        }
        $turnRuns = false;
        $pendingRequest = false;
        $last = null;
        try {
            foreach ([...$threads, ...$archived] as $thread) {
                if (! is_array($thread)) {
                    return AgentActivity::unreadable();
                }
                $status = $thread['status'] ?? null;
                $pending = is_array($thread['pendingRuntimeRequest'] ?? null) ? $thread['pendingRuntimeRequest'] : null;
                if ($pending !== null) {
                    $pendingRequest = true;
                }
                if (self::works($thread, $status, $pending)) {
                    $turnRuns = true;
                }
                $times = [
                    $thread['latestUserAuthoredMessageAt'] ?? $thread['latestUserMessageAt'] ?? null,
                    $thread['latestRunCompletedAt'] ?? null,
                    $pending['createdAt'] ?? null,
                ];
                foreach ($times as $time) {
                    if ($time === null) {
                        continue;
                    }
                    if (! is_string($time)) {
                        return AgentActivity::unreadable();
                    }
                    $unix = CarbonImmutable::parse($time)->getTimestamp();
                    $last = $last === null ? $unix : max($last, $unix);
                }
            }
        } catch (Throwable) {
            return AgentActivity::unreadable();
        }

        return AgentActivity::read($turnRuns, $last, $pendingRequest);
    }

    /**
     * A running turn or any pending runtime request blocks a server restart. T3 ends every pending request when it stops.
     * Returns null when the shell cannot be read.
     *
     * @param  array<array-key, mixed>  $shell
     */
    public static function restartBlocked(array $shell): ?bool
    {
        $activity = self::fromShell($shell);
        if (! $activity->readable) {
            return null;
        }
        if ($activity->turnRuns) {
            return true;
        }
        // fromShell read both lists and every thread as arrays.
        $threads = is_array($shell['threads']) ? $shell['threads'] : [];
        $archived = is_array($shell['archivedThreads'] ?? null) ? $shell['archivedThreads'] : [];
        foreach ([...$threads, ...$archived] as $thread) {
            if (is_array($thread) && is_array($thread['pendingRuntimeRequest'] ?? null)) {
                return true;
            }
        }

        return false;
    }

    /**
     * Only a blocking request waits for the user. A run that waits without one waits for its own work: a delegated thread, a
     * background command or a monitor. That run works, as does a run past an async question.
     *
     * @param  array<array-key, mixed>  $thread
     * @param  array<array-key, mixed>|null  $pending
     */
    private static function works(array $thread, mixed $status, ?array $pending): bool
    {
        $background = $thread['pendingBackgroundTasks'] ?? [];

        return in_array($status, self::Working, true)
            || in_array($thread['activityRunStatus'] ?? null, self::Working, true)
            || ($thread['blockedOnThreadWait'] ?? false) === true
            || (is_array($background) && $background !== [])
            || (($status === 'waiting' || ($thread['activityRunStatus'] ?? null) === 'waiting') && ! self::waitsForUser($pending));
    }

    /**
     * Whether a thread's pending runtime request waits for the user: a request is blocking unless it says it is not. The thread index
     * shows it as needs-input (docs/reference/conn.md#thread-index).
     *
     * @param  array<array-key, mixed>|null  $pending
     */
    public static function waitsForUser(?array $pending): bool
    {
        return $pending !== null && ($pending['blocking'] ?? true) !== false;
    }
}
