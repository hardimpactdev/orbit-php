<?php

declare(strict_types=1);

namespace App\Infrastructure\Processes;

use App\Domain\Shared\ResourceOperationException;
use Closure;
use Throwable;

/**
 * One shared time budget for the remote work of a Gateway request.
 *
 * Forward work ends a cleanup reserve before the deadline. Once the deadline has cut forward work
 * short, the reserve is left for the rollback and cleanup that follow, so a request that runs out
 * of time can still undo what it started before PHP-FPM ends it.
 */
final class CommandDeadline
{
    /** The reserve every API command keeps for cleanup at the end of its deadline. */
    public const float CleanupReserveSeconds = 20.0;

    private ?float $expiresAt = null;

    private float $cleanupReserveSeconds = 0.0;

    private ?float $activityEndsAt = null;

    private float $activitySeconds = 0.0;

    private float $seconds = 0.0;

    private bool $exceeded = false;

    private bool $bounded = false;

    private bool $cleaning = false;

    /** Seconds that callers hold back for later work of their own, such as a rollback; see `holding()`. */
    private float $heldSeconds = 0.0;

    /** @var Closure(): float */
    private readonly Closure $clock;

    /** @param (Closure(): float)|null $clock */
    public function __construct(?Closure $clock = null)
    {
        $this->clock = $clock ?? static fn (): float => microtime(true);
    }

    /**
     * Starts the deadline. A deadline that is already running is never extended, so an operation
     * with a longer budget of its own still ends inside the request that runs it.
     */
    public function start(float $seconds, float $cleanupReserveSeconds = 0.0): void
    {
        $expiresAt = ($this->clock)() + $seconds;
        $running = $this->expiresAt !== null;

        if ($running && $this->expiresAt <= $expiresAt) {
            return;
        }

        $this->seconds = $seconds;
        $this->expiresAt = $expiresAt;
        // A shorter nested deadline keeps the cleanup reserve of the request around it.
        $this->cleanupReserveSeconds = $running
            ? max($this->cleanupReserveSeconds, $cleanupReserveSeconds)
            : $cleanupReserveSeconds;
        $this->exceeded = false;
    }

    /**
     * Starts the deadline of one request and returns the closure that ends it. Ending restores the deadline
     * that ran before, so a request nested in another, such as one call of an MCP tool batch, can neither
     * extend nor clear the deadline of the request around it. A nested request that ran out of forward time
     * does not hand the outer reserve to the next one: that request finds no forward time left.
     *
     * @return Closure(): void
     */
    public function startRequest(float $seconds, float $cleanupReserveSeconds): Closure
    {
        $saved = [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded];
        $this->start($seconds, $cleanupReserveSeconds);

        return function () use ($saved): void {
            [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded] = $saved;
        };
    }

    /**
     * Runs one operation under its own deadline, then restores the deadline around it. The operation
     * never extends a running deadline, and it cannot clear the request's deadline for work after it.
     *
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     *
     * @phpstan-impure
     */
    public function within(float $seconds, Closure $operation): mixed
    {
        $saved = [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded];
        $this->start($seconds);

        try {
            return $operation();
        } finally {
            $exceeded = $this->exceeded;
            [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded] = $saved;
            // Once forward work ran out, the request's own cleanup keeps the reserve.
            $this->exceeded = $this->exceeded || $exceeded;
        }
    }

    /**
     * Caps forward work locally without charging the surrounding request's cleanup reserve or holds against
     * that local budget. Only expiry of the parent's forward-work deadline releases its cleanup reserve;
     * a caught local expiry does not. Forward work never enters the parent's cleanup mode.
     *
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     *
     * @phpstan-impure
     */
    public function withinForwardWork(float $seconds, Closure $operation): mixed
    {
        $parentExceeded = $this->exceeded;
        $parentForwardDeadline = $this->expiresAt === null
            ? null
            : $this->expiresAt - $this->cleanupReserveSeconds - $this->heldSeconds;
        $this->exceeded = false;

        try {
            return $this->within($seconds + $this->cleanupReserveSeconds + $this->heldSeconds, $operation);
        } finally {
            $this->exceeded = $parentExceeded || (
                $this->exceeded
                && $parentForwardDeadline !== null
                && ($this->clock)() >= $parentForwardDeadline
            );
        }
    }

    /**
     * Runs work with `$seconds` more held back from it, for the work that must follow it whatever
     * happens, such as the rollback of a failed create. The hold ends with the work, so the later work
     * gets that time even after this work ran out of time.
     *
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     */
    public function holding(float $seconds, Closure $operation): mixed
    {
        $this->heldSeconds += $seconds;

        try {
            return $operation();
        } finally {
            $this->heldSeconds -= $seconds;
        }
    }

    /**
     * Limits a synchronous request within its caller's budget. Forward work leaves cleanup time
     * available only to callers that explicitly enter cleanup.
     *
     * @return Closure(): void
     */
    public function startBoundedRequest(float $forwardSeconds, float $cleanupSeconds, float $activitySeconds = 0.0): Closure
    {
        $saved = [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded, $this->bounded, $this->cleaning, $this->activityEndsAt, $this->activitySeconds];
        $now = ($this->clock)();
        $parentEnd = $this->expiresAt ?? INF;
        $forwardEnd = min($now + $forwardSeconds, $parentEnd - $this->cleanupReserveSeconds - $this->heldSeconds);
        $this->expiresAt = min($forwardEnd + $cleanupSeconds + $this->heldSeconds, $parentEnd);
        $this->cleanupReserveSeconds = max(0.0, $this->expiresAt - $forwardEnd - $this->heldSeconds);
        $this->activityEndsAt = min($this->expiresAt + $activitySeconds, $parentEnd);
        $this->activitySeconds = $activitySeconds;
        $this->seconds = $forwardSeconds + $cleanupSeconds;
        $this->exceeded = false;
        $this->bounded = true;
        $this->cleaning = false;

        return function () use ($saved): void {
            [$this->expiresAt, $this->seconds, $this->cleanupReserveSeconds, $this->exceeded, $this->bounded, $this->cleaning, $this->activityEndsAt, $this->activitySeconds] = $saved;
        };
    }

    public function isBounded(): bool
    {
        return $this->bounded;
    }

    /**
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     */
    public function cleanup(Closure $operation): mixed
    {
        if (! $this->bounded || $this->cleaning) {
            return $operation();
        }

        return $this->duringCleanup(
            min($this->expiresAt ?? INF, ($this->clock)() + $this->cleanupReserveSeconds),
            $operation,
        );
    }

    /**
     * Stores the terminal Activity in the reserve after cleanup. The save gets at most its own
     * small allowance even when forward work and cleanup finish early.
     *
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     */
    public function finalizeActivity(Closure $operation): mixed
    {
        return $this->duringCleanup(
            min($this->activityEndsAt ?? INF, ($this->clock)() + $this->activitySeconds),
            $operation,
        );
    }

    /**
     * @template T
     *
     * @param  Closure(): T  $operation
     * @return T
     */
    private function duringCleanup(float $expiresAt, Closure $operation): mixed
    {
        $end = $this->expiresAt;
        $cleaning = $this->cleaning;
        $this->expiresAt = $expiresAt;
        $this->cleaning = true;

        try {
            return $operation();
        } catch (Throwable $exception) {
            if ($this->remaining() <= 0.001 && ! ($exception instanceof ResourceOperationException && $exception->errorCode === 'command.deadline_exceeded')) {
                throw $this->exceeded($exception);
            }

            throw $exception;
        } finally {
            $this->expiresAt = $end;
            $this->cleaning = $cleaning;
        }
    }

    public function causedTimeout(Throwable $exception): bool
    {
        do {
            if ($exception instanceof ResourceOperationException && $exception->errorCode === 'command.deadline_exceeded') {
                return true;
            }

            $exception = $exception->getPrevious();
        } while ($exception !== null);

        return $this->bounded && $this->remaining() <= 0.001;
    }

    public function clear(): void
    {
        $this->expiresAt = null;
        $this->cleanupReserveSeconds = 0.0;
        $this->activityEndsAt = null;
        $this->activitySeconds = 0.0;
        $this->exceeded = false;
        $this->bounded = false;
        $this->cleaning = false;
    }

    private function remaining(): float
    {
        $remaining = ($this->expiresAt ?? INF) - ($this->clock)() - $this->heldSeconds;

        return ($this->bounded ? $this->cleaning : $this->exceeded)
            ? $remaining
            : $remaining - $this->cleanupReserveSeconds;
    }

    public function cap(float $localTimeout): float
    {
        $remaining = $this->remaining();

        if ($remaining <= 0.0) {
            throw $this->exceeded();
        }

        return min($localTimeout, $remaining);
    }

    /** Marks forward work as over, which releases the cleanup reserve, and returns the error to throw. */
    public function exceeded(?Throwable $previous = null): ResourceOperationException
    {
        $this->exceeded = true;

        return new ResourceOperationException(
            'command.deadline_exceeded',
            sprintf('The %d-second command deadline was exceeded.', (int) round($this->seconds)),
            504,
            $previous,
        );
    }
}
